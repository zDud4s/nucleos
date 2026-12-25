//! Triage rules: closes the owner's open decisions that a rule can prove are noise, and says why.
//!
//! Every close is a `closed` row with `closed_reason`, `closed_by` (`rule:<name>`), `closed_at` and, for
//! a copy, `duplicate_of`: nothing is deleted, and `reopen` puts a row back. A row the owner reopened
//! (`reopened_at` set) is never closed by a rule again. A family with no safe equivalent of the owner's
//! own close stays open and is only counted as `skipped`: the queue-owned land conflict and the
//! infra-only red gate are owned by the queue and by `tree_job::retry`, so a rule here must not answer
//! them.
//!
//! The cause of a decision is structured: an emitter passes a `Cause` (`set_cause`). Free text is read
//! only by `classify_text`, and only when a run asks for the one-time backlog cleanup.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use chrono::Utc;
use rand::RngExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::answered_in_spec::{self, AnswerHost};
use super::dep_path;
use super::model::SpecStatus;
use super::orphan_decision;
use super::stale_park_landed;
use super::store::{StoreError, normalize_question};
use super::triage_rules_inherited;
use crate::tree_job::branch_dropped;

/// Why a rule closed a row. The wire spelling is `as_str`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    SpecDone,
    SpecAbandoned,
    SpecGone,
    Duplicate,
    StalePark,
    QueueLandConflict,
    InfraGate,
    WaitsForSibling,
    DependencyResolved,
    BranchDropped,
    TreeWorkLanded,
    OrphanDecision,
    AnsweredInSpec,
    NotAQuestion,
    Inherited,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::SpecDone => "spec_done",
            Reason::SpecAbandoned => "spec_abandoned",
            Reason::SpecGone => "spec_gone",
            Reason::Duplicate => "duplicate",
            Reason::StalePark => "stale_park",
            Reason::QueueLandConflict => "queue_land_conflict",
            Reason::InfraGate => "infra_gate",
            Reason::WaitsForSibling => "waits_for_sibling",
            Reason::DependencyResolved => "dependency_resolved",
            Reason::BranchDropped => "branch_dropped",
            Reason::TreeWorkLanded => "tree_work_landed",
            Reason::OrphanDecision => "orphan_decision",
            Reason::AnsweredInSpec => "answered_in_spec",
            Reason::NotAQuestion => "not_a_question",
            Reason::Inherited => "inherited",
        }
    }

    /// The name a close is attributed to: `rule:<name>`. The name is the reason's own spelling,
    /// except for the `dep_path_form` and `stale_park_landed` rules.
    fn actor(self) -> String {
        let name = match self {
            Reason::DependencyResolved => "dep_path_form",
            Reason::TreeWorkLanded => "stale_park_landed",
            Reason::NotAQuestion => "extractor_error",
            Reason::Inherited => "inherited_point",
            other => other.as_str(),
        };
        format!("rule:{name}")
    }
}

/// The structured cause an emitter attaches to a decision it opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cause {
    /// A tree whose branches are all parked; one open decision per tree is enough.
    StalePark { tree: String },
    /// A land conflict the queue owns and resolves itself.
    QueueLandConflict,
    /// A red gate whose findings are all infrastructure, which `tree_job::retry` retries.
    InfraGate,
    /// A node blocked only on `waits-for: <sibling>`; `tree_job::waits_for` closes the decision once
    /// that sibling landed or is gone, which also resumes the branch.
    WaitsFor { sibling: String },
}

impl Cause {
    pub fn reason(&self) -> Reason {
        match self {
            Cause::StalePark { .. } => Reason::StalePark,
            Cause::QueueLandConflict => Reason::QueueLandConflict,
            Cause::InfraGate => Reason::InfraGate,
            Cause::WaitsFor { .. } => Reason::WaitsForSibling,
        }
    }
}

/// Records the cause of a tree decision (and, for a stale park, its tree). A missing `decisions` table
/// or row changes nothing.
pub async fn set_cause(
    pool: &SqlitePool,
    decision_id: &str,
    cause: &Cause,
) -> Result<(), StoreError> {
    if !has_decisions(pool).await? {
        return Ok(());
    }
    let json = serde_json::to_string(cause).map_err(|e| StoreError::Invalid(e.to_string()))?;
    sqlx::query("UPDATE decisions SET cause = ? WHERE id = ?")
        .bind(json)
        .bind(decision_id)
        .execute(pool)
        .await?;
    if let Cause::StalePark { tree } = cause {
        sqlx::query("UPDATE decisions SET tree_id = ? WHERE id = ? AND tree_id IS NULL")
            .bind(tree)
            .bind(decision_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Reads a cause out of free text. Conservative on purpose: it only answers for the exact sentences the
/// emitters wrote, and is used by the one-time backlog cleanup, never by a live emitter.
pub fn classify_text(text: &str) -> Option<Cause> {
    if let Some(rest) = text.strip_prefix("Tree ")
        && text.contains("has had only parked branches")
    {
        let tree = rest.split_whitespace().next()?;
        return Some(Cause::StalePark {
            tree: tree.to_owned(),
        });
    }
    if text.contains("The merge of branch") && text.contains("resolution attempts did not land it")
    {
        return Some(Cause::QueueLandConflict);
    }
    let lower = text.to_lowercase();
    if lower.contains("infrastructure failure") && lower.contains("gate") {
        return Some(Cause::InfraGate);
    }
    None
}

/// What one pass did: rows closed and rows left open on purpose, each counted per reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunReport {
    pub run_id: String,
    pub closed: BTreeMap<String, usize>,
    pub skipped: BTreeMap<String, usize>,
}

impl RunReport {
    pub(super) fn closed(&mut self, reason: Reason) {
        *self.closed.entry(reason.as_str().to_owned()).or_default() += 1;
    }

    fn skipped(&mut self, reason: Reason) {
        *self.skipped.entry(reason.as_str().to_owned()).or_default() += 1;
    }

    pub fn total_closed(&self) -> usize {
        self.closed.values().sum()
    }
}

fn new_run_id() -> String {
    let bytes = rand::rng().random::<[u8; 4]>();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("triage-{}-{hex}", Utc::now().format("%Y%m%dT%H%M%S"))
}

async fn has_decisions(pool: &SqlitePool) -> Result<bool, StoreError> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'decisions'",
    )
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

pub(super) async fn close_question(
    pool: &SqlitePool,
    run_id: &str,
    id: &str,
    reason: Reason,
    duplicate_of: Option<&str>,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "UPDATE spec_questions SET status = 'closed', closed_reason = ?, closed_by = ?, \
         closed_at = ?, duplicate_of = ?, triage_run_id = ? WHERE id = ? AND status = 'open'",
    )
    .bind(reason.as_str())
    .bind(reason.actor())
    .bind(Utc::now().to_rfc3339())
    .bind(duplicate_of)
    .bind(run_id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

async fn close_decision(
    pool: &SqlitePool,
    run_id: &str,
    id: &str,
    reason: Reason,
    duplicate_of: Option<&str>,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "UPDATE decisions SET status = 'closed', closed_reason = ?, closed_by = ?, \
         closed_at = ?, duplicate_of = ?, triage_run_id = ? WHERE id = ? AND status = 'open'",
    )
    .bind(reason.as_str())
    .bind(reason.actor())
    .bind(Utc::now().to_rfc3339())
    .bind(duplicate_of)
    .bind(run_id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Closes one open tree decision for `reason` on behalf of a rule whose side effects the caller already
/// applied (`tree_job::waits_for`). `false` when it was not open, or when the owner reopened it.
pub async fn close_decision_by_rule(
    pool: &SqlitePool,
    run_id: &str,
    id: &str,
    reason: Reason,
) -> Result<bool, StoreError> {
    let result = sqlx::query(
        "UPDATE decisions SET status = 'closed', closed_reason = ?, closed_by = ?, \
         closed_at = ?, triage_run_id = ? WHERE id = ? AND status = 'open' AND reopened_at IS NULL",
    )
    .bind(reason.as_str())
    .bind(reason.actor())
    .bind(Utc::now().to_rfc3339())
    .bind(run_id)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Closes the open questions of a spec that has just become done or abandoned. Any other status closes
/// nothing. Returns how many rows it closed.
pub async fn close_questions_of_spec(
    pool: &SqlitePool,
    spec_id: &str,
    status: SpecStatus,
) -> Result<usize, StoreError> {
    let reason = match status {
        SpecStatus::Done => Reason::SpecDone,
        SpecStatus::Abandoned => Reason::SpecAbandoned,
        _ => return Ok(0),
    };
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM spec_questions \
         WHERE spec_id = ? AND status = 'open' AND reopened_at IS NULL",
    )
    .bind(spec_id)
    .fetch_all(pool)
    .await?;
    let run_id = format!("transition-{}", new_run_id());
    let mut closed = 0;
    for id in ids {
        if close_question(pool, &run_id, &id, reason, None).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// One pass of every rule. Idempotent: a second pass over the same rows closes nothing. With
/// `backlog_cleanup`, decisions with no stored cause are also classified from their text.
pub async fn run_rules(pool: &SqlitePool, backlog_cleanup: bool) -> Result<RunReport, StoreError> {
    run_rules_with(pool, backlog_cleanup, None).await
}

/// `run_rules` with a host for rule 2 (answered in the spec): without one, the specs marked "to
/// classify" keep their mark and no model is called.
pub async fn run_rules_with(
    pool: &SqlitePool,
    backlog_cleanup: bool,
    host: Option<&dyn AnswerHost>,
) -> Result<RunReport, StoreError> {
    let mut report = RunReport {
        run_id: new_run_id(),
        ..RunReport::default()
    };
    for _ in 0..triage_rules_inherited::close_extractor_errors(pool, &report.run_id).await? {
        report.closed(Reason::NotAQuestion);
    }
    close_questions_of_finished_specs(pool, &mut report).await?;
    dep_path::close_resolved(pool, &mut report).await?;
    dedup_questions(pool, &mut report).await?;
    if let Some(host) = host {
        answered_in_spec::classify_marked(pool, host, &mut report).await?;
        for _ in 0..triage_rules_inherited::close_inherited(pool, &report.run_id, host).await? {
            report.closed(Reason::Inherited);
        }
    }
    if has_decisions(pool).await? {
        for _ in 0..branch_dropped::close_dropped(pool, &report.run_id).await? {
            report.closed(Reason::BranchDropped);
        }
        // Before the stale park dedup, so no copy is closed pointing at a keeper closed here.
        for _ in 0..stale_park_landed::close_landed(pool, &report.run_id).await? {
            report.closed(Reason::TreeWorkLanded);
        }
        for _ in 0..orphan_decision::close_orphans(pool, &report.run_id).await? {
            report.closed(Reason::OrphanDecision);
        }
        triage_decisions(pool, backlog_cleanup, &mut report).await?;
    }
    Ok(report)
}

async fn close_questions_of_finished_specs(
    pool: &SqlitePool,
    report: &mut RunReport,
) -> Result<(), StoreError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT q.id, s.status FROM spec_questions q JOIN specs s ON s.id = q.spec_id \
         WHERE q.status = 'open' AND q.reopened_at IS NULL AND q.id LIKE 'sq-%' \
         AND s.status IN ('done', 'abandoned') ORDER BY q.created_at, q.id",
    )
    .fetch_all(pool)
    .await?;
    for (id, status) in rows {
        let reason = if status == "done" {
            Reason::SpecDone
        } else {
            Reason::SpecAbandoned
        };
        if close_question(pool, &report.run_id, &id, reason, None).await? {
            report.closed(reason);
        }
    }
    // A question whose spec row is missing (deleted, never rekeyed) can never be settled by a
    // transition, so it would wait for ever.
    let orphans: Vec<String> = sqlx::query_scalar(
        "SELECT q.id FROM spec_questions q \
         WHERE q.status = 'open' AND q.reopened_at IS NULL AND q.id LIKE 'sq-%' \
         AND NOT EXISTS (SELECT 1 FROM specs s WHERE s.id = q.spec_id) \
         ORDER BY q.created_at, q.id",
    )
    .fetch_all(pool)
    .await?;
    for id in orphans {
        if close_question(pool, &report.run_id, &id, Reason::SpecGone, None).await? {
            report.closed(Reason::SpecGone);
        }
    }
    Ok(())
}

async fn dedup_questions(pool: &SqlitePool, report: &mut RunReport) -> Result<(), StoreError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, spec_id, question FROM spec_questions \
         WHERE status = 'open' AND reopened_at IS NULL ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut keepers: HashMap<(String, String), String> = HashMap::new();
    for (id, spec_id, question) in rows {
        let key = (spec_id, normalize_question(&question));
        match keepers.get(&key) {
            Some(keeper) => {
                if close_question(pool, &report.run_id, &id, Reason::Duplicate, Some(keeper))
                    .await?
                {
                    report.closed(Reason::Duplicate);
                }
            }
            None => {
                keepers.insert(key, id);
            }
        }
    }
    Ok(())
}

struct OpenDecision {
    id: String,
    tree_id: Option<String>,
    node_id: Option<String>,
    question: String,
    cause: Option<Cause>,
}

/// The text a tree decision is compared by for dedup: `normalize_question`, then every word-bounded
/// hex run of seven or more characters and then every run of digits becomes `#`. Spec questions keep
/// `normalize_question`, which masks nothing.
fn normalize_for_dedup(text: &str) -> String {
    static HASH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b[0-9a-f]{7,}\b").expect("valid hash pattern"));
    static DIGITS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+").expect("valid digit pattern"));
    let base = normalize_question(text);
    let hashed = HASH.replace_all(&base, "#");
    DIGITS
        .replace_all(&hashed, "#")
        .trim_end_matches(['.', '?', '!', ':', ';', ','])
        .trim()
        .to_owned()
}

/// What makes two tree decisions copies of each other. `kind` is the id scheme, so rows of different
/// kinds never merge.
#[derive(PartialEq, Eq, Hash)]
struct DedupKey {
    tree_id: Option<String>,
    node_id: Option<String>,
    kind: &'static str,
    text: String,
}

async fn triage_decisions(
    pool: &SqlitePool,
    backlog_cleanup: bool,
    report: &mut RunReport,
) -> Result<(), StoreError> {
    type RawDecision = (
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );
    let raw: Vec<RawDecision> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, cause FROM decisions \
             WHERE status = 'open' AND reopened_at IS NULL ORDER BY at, id",
    )
    .fetch_all(pool)
    .await?;

    let mut rows = Vec::with_capacity(raw.len());
    for (id, mut tree_id, node_id, question, cause_json) in raw {
        let mut cause: Option<Cause> = cause_json.and_then(|json| serde_json::from_str(&json).ok());
        let mut classified = false;
        if cause.is_none()
            && let Some(tree) = id.strip_prefix("stale-park-")
        {
            // The emitter's own id scheme is structure, not free text.
            cause = Some(Cause::StalePark {
                tree: tree.to_owned(),
            });
            classified = true;
        }
        if cause.is_none() && backlog_cleanup {
            cause = classify_text(&question);
            classified = cause.is_some();
        }
        if classified && let Some(cause) = &cause {
            let json =
                serde_json::to_string(cause).map_err(|e| StoreError::Invalid(e.to_string()))?;
            sqlx::query("UPDATE decisions SET cause = ? WHERE id = ?")
                .bind(json)
                .bind(&id)
                .execute(pool)
                .await?;
        }
        if tree_id.is_none()
            && let Some(Cause::StalePark { tree }) = &cause
        {
            sqlx::query("UPDATE decisions SET tree_id = ? WHERE id = ?")
                .bind(tree)
                .bind(&id)
                .execute(pool)
                .await?;
            tree_id = Some(tree.clone());
        }
        rows.push(OpenDecision {
            id,
            tree_id,
            node_id,
            question,
            cause,
        });
    }

    // Stale parks: one open per tree, the oldest.
    let mut parks: HashMap<String, String> = HashMap::new();
    let mut closed_ids: Vec<String> = Vec::new();
    for row in &rows {
        let Some(Cause::StalePark { tree }) = &row.cause else {
            continue;
        };
        match parks.get(tree) {
            Some(keeper) => {
                if close_decision(
                    pool,
                    &report.run_id,
                    &row.id,
                    Reason::StalePark,
                    Some(keeper),
                )
                .await?
                {
                    report.closed(Reason::StalePark);
                    closed_ids.push(row.id.clone());
                }
            }
            None => {
                parks.insert(tree.clone(), row.id.clone());
            }
        }
    }

    // Queue-owned conflicts and infra-only gates: no safe equivalent of an owner close here.
    for row in &rows {
        if let Some(cause @ (Cause::QueueLandConflict | Cause::InfraGate)) = &row.cause {
            report.skipped(cause.reason());
        }
    }

    // Plain copies: same tree, node, id kind and masked text; `pending-*` notices and caused rows are
    // left alone. `ticket-*` rows keep the newest open one as canonical (rows are oldest first, so
    // they are walked last to first); every other kind keeps the oldest.
    let is_ticket = |row: &OpenDecision| row.id.starts_with("ticket-");
    let ordered = rows
        .iter()
        .filter(|row| !is_ticket(row))
        .chain(rows.iter().rev().filter(|row| is_ticket(row)));
    let mut keepers: HashMap<DedupKey, String> = HashMap::new();
    for row in ordered {
        if row.cause.is_some() || row.id.starts_with("pending-") || closed_ids.contains(&row.id) {
            continue;
        }
        let kind = if is_ticket(row) {
            "ticket"
        } else if row.id.starts_with("d-") {
            "d"
        } else {
            "other"
        };
        let key = DedupKey {
            tree_id: row.tree_id.clone(),
            node_id: row.node_id.clone(),
            kind,
            text: normalize_for_dedup(&row.question),
        };
        match keepers.get(&key) {
            Some(keeper) => {
                if close_decision(
                    pool,
                    &report.run_id,
                    &row.id,
                    Reason::Duplicate,
                    Some(keeper),
                )
                .await?
                {
                    report.closed(Reason::Duplicate);
                }
            }
            None => {
                keepers.insert(key, row.id.clone());
            }
        }
    }
    Ok(())
}

/// Puts a row back to `open`, recording who reopened it. A row closed with a reason or any row
/// that was answered (by the triage job, by an accepted proposal or by the owner in their own
/// words) can be reopened; an open row is refused. A rule never
/// closes it again. Work an answer already relaunched is not undone.
pub async fn reopen(pool: &SqlitePool, id: &str, by: &str) -> Result<(), StoreError> {
    // A closed row, a question the triage job answered (`answered` with a reason) or an accepted
    // proposal: all go back to `open`; the answer is cleared so the owner decides, and the citation
    // stays as context.
    const SET: &str = "SET status = 'open', closed_reason = NULL, closed_by = NULL, \
        closed_at = NULL, duplicate_of = NULL, triage_run_id = NULL, reopened_at = ?, \
        reopened_by = ?, \
        answer = CASE WHEN status = 'answered' THEN NULL ELSE answer END, \
        answered_at = CASE WHEN status = 'answered' THEN NULL ELSE answered_at END \
        WHERE id = ? AND ((closed_reason IS NOT NULL AND status IN ('closed', 'answered')) \
        OR status = 'answered')";
    let tables: &[&str] = if has_decisions(pool).await? {
        &["spec_questions", "decisions"]
    } else {
        &["spec_questions"]
    };
    let mut found = false;
    for table in tables {
        let exists: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE id = ?"
        )))
        .bind(id)
        .fetch_one(pool)
        .await?;
        if exists == 0 {
            continue;
        }
        found = true;
        let result = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE {table} {SET}")))
            .bind(Utc::now().to_rfc3339())
            .bind(by)
            .bind(id)
            .execute(pool)
            .await?;
        if result.rows_affected() > 0 {
            return Ok(());
        }
    }
    if found {
        Err(StoreError::Invalid(format!(
            "{id} is not closed or answered"
        )))
    } else {
        Err(StoreError::NotFound(format!("decision {id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::store::{
        self, DecisionFilter, add_question, list_owner_decisions, list_owner_decisions_filtered,
    };

    async fn spec(pool: &SqlitePool, path: &str) -> String {
        store::upsert_by_path(pool, None, path, "Title", "sha-1")
            .await
            .unwrap()
            .id
    }

    async fn raw_question(pool: &SqlitePool, id: &str, spec_id: &str, text: &str, at: &str) {
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, status, created_at) \
             VALUES (?, ?, ?, 'open', ?)",
        )
        .bind(id)
        .bind(spec_id)
        .bind(text)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn raw_decision(
        pool: &SqlitePool,
        id: &str,
        tree: Option<&str>,
        node: &str,
        text: &str,
        at: &str,
    ) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status) \
             VALUES (?, ?, ?, ?, 'agent', ?, 'open')",
        )
        .bind(id)
        .bind(tree)
        .bind(node)
        .bind(text)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn status_of(pool: &SqlitePool, table: &str, id: &str) -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT status FROM {table} WHERE id = ?"
        )))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn dep_question(pool: &SqlitePool, id: &str, spec_id: &str, path: &str) {
        let text = format!(
            "Depends on `{path}`, which is not a known spec: does it exist, or is the path wrong?"
        );
        raw_question(pool, id, spec_id, &text, "2026-01-01T00:00:00Z").await;
    }

    #[tokio::test]
    async fn dep_path_form_closes_a_known_target_and_records_the_edge() {
        let pool = crate::testdb::fresh_pool().await;
        let asking = spec(&pool, "<state_dir>/specs/asking.md").await;
        let target = spec(&pool, "<state_dir>/specs/target.md").await;
        dep_question(&pool, "sq-dep", &asking, r".ai\specs\target.md").await;
        dep_question(&pool, "sq-self", &asking, "specs/asking.md").await;
        dep_question(&pool, "sq-ghost", &asking, "specs/ghost.md").await;

        let report = run_rules(&pool, false).await.unwrap();

        assert_eq!(report.closed.get("dependency_resolved"), Some(&2));
        let by: (String, String) = sqlx::query_as(
            "SELECT closed_reason, closed_by FROM spec_questions WHERE id = 'sq-dep'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            by,
            (
                "dependency_resolved".to_owned(),
                "rule:dep_path_form".to_owned()
            )
        );
        assert_eq!(status_of(&pool, "spec_questions", "sq-ghost").await, "open");
        let edges: Vec<(String, String)> =
            sqlx::query_as("SELECT spec_id, depends_on FROM spec_deps")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(edges, vec![(asking, target)]);

        reopen(&pool, "sq-dep", "owner").await.unwrap();
        run_rules(&pool, false).await.unwrap();
        assert_eq!(status_of(&pool, "spec_questions", "sq-dep").await, "open");
    }

    #[test]
    fn classify_text_only_answers_for_the_emitters_sentences() {
        assert_eq!(
            classify_text("Tree t-1 (goal) has had only parked branches for a day"),
            Some(Cause::StalePark {
                tree: "t-1".to_owned()
            })
        );
        assert_eq!(
            classify_text(
                "The merge of branch a conflicts and 3 resolution attempts did not land it: x"
            ),
            Some(Cause::QueueLandConflict)
        );
        assert_eq!(classify_text("Should we merge branch a?"), None);
        assert_eq!(classify_text("Tree t-1 is fine"), None);
    }

    #[test]
    fn cause_serializes_tagged_by_kind() {
        let json = serde_json::to_string(&Cause::StalePark {
            tree: "t".to_owned(),
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"stale_park","tree":"t"}"#);
        assert_eq!(
            serde_json::from_str::<Cause>(r#"{"kind":"infra_gate"}"#).unwrap(),
            Cause::InfraGate
        );
    }

    #[tokio::test]
    async fn questions_of_done_and_abandoned_specs_close_and_others_stay() {
        let pool = crate::testdb::fresh_pool().await;
        let done = spec(&pool, "a.md").await;
        let dropped = spec(&pool, "b.md").await;
        let live = spec(&pool, "c.md").await;
        let q_done = add_question(&pool, &done, "Q1?").await.unwrap();
        let q_dropped = add_question(&pool, &dropped, "Q2?").await.unwrap();
        let q_live = add_question(&pool, &live, "Q3?").await.unwrap();
        store::set_status(&pool, &done, SpecStatus::Done, None)
            .await
            .unwrap();
        // The transition hook closed the done one already; the abandoned one goes through the sweep.
        sqlx::query("UPDATE specs SET status = 'abandoned' WHERE id = ?")
            .bind(&dropped)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(status_of(&pool, "spec_questions", &q_done).await, "closed");
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("spec_abandoned"), Some(&1));
        assert_eq!(
            status_of(&pool, "spec_questions", &q_dropped).await,
            "closed"
        );
        assert_eq!(status_of(&pool, "spec_questions", &q_live).await, "open");
        let listed = list_owner_decisions(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, q_live);
    }

    #[tokio::test]
    async fn an_audit_or_extraction_that_finishes_a_spec_closes_its_questions() {
        let pool = crate::testdb::fresh_pool().await;
        let audited = spec(&pool, "a.md").await;
        let extracted = spec(&pool, "b.md").await;
        let q_audited = add_question(&pool, &audited, "Q1?").await.unwrap();
        let q_extracted = add_question(&pool, &extracted, "Q2?").await.unwrap();
        let sha: String = sqlx::query_scalar("SELECT content_sha FROM specs WHERE id = ?")
            .bind(&audited)
            .fetch_one(&pool)
            .await
            .unwrap();
        store::set_audit_result(&pool, &audited, SpecStatus::Done, None, &sha)
            .await
            .unwrap();
        store::set_extraction_result(
            &pool,
            &extracted,
            crate::spec_backlog::model::SpecKind::Spec,
            SpecStatus::Abandoned,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&pool, "spec_questions", &q_audited).await,
            "closed"
        );
        assert_eq!(
            status_of(&pool, "spec_questions", &q_extracted).await,
            "closed"
        );
    }

    #[tokio::test]
    async fn a_question_whose_spec_row_is_gone_is_swept_once() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let q = add_question(&pool, &id, "Q?").await.unwrap();
        sqlx::query("DELETE FROM specs WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let first = run_rules(&pool, false).await.unwrap();
        assert_eq!(first.closed.get("spec_gone"), Some(&1));
        assert_eq!(status_of(&pool, "spec_questions", &q).await, "closed");
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
    }

    #[tokio::test]
    async fn a_close_records_who_why_and_when_and_a_second_run_closes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let q = add_question(&pool, &id, "Q?").await.unwrap();
        sqlx::query("UPDATE specs SET status = 'done' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let first = run_rules(&pool, false).await.unwrap();
        assert_eq!(first.total_closed(), 1);
        let rows = list_owner_decisions_filtered(
            &pool,
            &DecisionFilter {
                status: Some("closed".to_owned()),
                closed_by: Some("rule:spec_done".to_owned()),
                reason: Some("spec_done".to_owned()),
                ..DecisionFilter::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, q);
        assert_eq!(
            rows[0].triage.triage_run_id.as_deref(),
            Some(&*first.run_id)
        );
        assert!(rows[0].triage.closed_at.is_some());
        let second = run_rules(&pool, false).await.unwrap();
        assert_eq!(second.total_closed(), 0);
    }

    #[tokio::test]
    async fn duplicate_questions_keep_the_oldest_and_point_at_it() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        raw_question(&pool, "sq-1", &id, "Which db?", "2026-10-01T00:00:00+00:00").await;
        raw_question(
            &pool,
            "sq-2",
            &id,
            "  which   DB??",
            "2026-10-02T00:00:00+00:00",
        )
        .await;
        raw_question(
            &pool,
            "sq-3",
            &id,
            "Another thing?",
            "2026-10-03T00:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), Some(&1));
        assert_eq!(status_of(&pool, "spec_questions", "sq-1").await, "open");
        assert_eq!(status_of(&pool, "spec_questions", "sq-2").await, "closed");
        assert_eq!(status_of(&pool, "spec_questions", "sq-3").await, "open");
        let dup: Option<String> =
            sqlx::query_scalar("SELECT duplicate_of FROM spec_questions WHERE id = 'sq-2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(dup.as_deref(), Some("sq-1"));
    }

    #[tokio::test]
    async fn equal_questions_of_different_specs_are_never_collapsed() {
        let pool = crate::testdb::fresh_pool().await;
        let a = spec(&pool, "a.md").await;
        let b = spec(&pool, "b.md").await;
        raw_question(&pool, "sq-1", &a, "Which db?", "2026-10-01T00:00:00+00:00").await;
        raw_question(&pool, "sq-2", &b, "which db?", "2026-10-02T00:00:00+00:00").await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), None);
        assert_eq!(status_of(&pool, "spec_questions", "sq-1").await, "open");
        assert_eq!(status_of(&pool, "spec_questions", "sq-2").await, "open");
    }

    #[tokio::test]
    async fn duplicate_question_close_is_by_rule_idempotent_and_reopen_restores() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        raw_question(&pool, "sq-1", &id, "Which db?", "2026-10-01T00:00:00+00:00").await;
        raw_question(
            &pool,
            "sq-2",
            &id,
            "WHICH  db??",
            "2026-10-02T00:00:00+00:00",
        )
        .await;
        let first = run_rules(&pool, false).await.unwrap();
        assert_eq!(first.closed.get("duplicate"), Some(&1));
        let by: Option<String> =
            sqlx::query_scalar("SELECT closed_by FROM spec_questions WHERE id = 'sq-2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(by.as_deref(), Some("rule:duplicate"));
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
        assert_eq!(status_of(&pool, "spec_questions", "sq-1").await, "open");
        reopen(&pool, "sq-2", "owner").await.unwrap();
        assert_eq!(status_of(&pool, "spec_questions", "sq-2").await, "open");
        let dup: Option<String> =
            sqlx::query_scalar("SELECT duplicate_of FROM spec_questions WHERE id = 'sq-2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(dup.is_none());
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
        assert_eq!(status_of(&pool, "spec_questions", "sq-2").await, "open");
    }

    #[tokio::test]
    async fn add_question_returns_the_open_twin_instead_of_a_second_row() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let first = add_question(&pool, &id, "Which db?").await.unwrap();
        let again = add_question(&pool, &id, "which db? ").await.unwrap();
        assert_eq!(first, again);
        sqlx::query("UPDATE spec_questions SET status = 'triage' WHERE id = ?")
            .bind(&first)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(add_question(&pool, &id, "Which db?").await.unwrap(), first);
        sqlx::query("UPDATE spec_questions SET status = 'answered' WHERE id = ?")
            .bind(&first)
            .execute(&pool)
            .await
            .unwrap();
        assert_ne!(add_question(&pool, &id, "Which db?").await.unwrap(), first);
    }

    #[tokio::test]
    async fn stale_parks_keep_one_per_tree_and_fill_the_tree_id() {
        let pool = crate::testdb::fresh_pool().await;
        raw_decision(
            &pool,
            "stale-park-t1",
            None,
            "n",
            "Tree t1 (g) has had only parked branches",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "d-old-park",
            None,
            "n",
            "Tree t1 (g) has had only parked branches",
            "2026-10-02T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "stale-park-t2",
            None,
            "n",
            "Tree t2 (g) has had only parked branches",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, true).await.unwrap();
        assert_eq!(report.closed.get("stale_park"), Some(&1));
        assert_eq!(status_of(&pool, "decisions", "stale-park-t1").await, "open");
        assert_eq!(status_of(&pool, "decisions", "d-old-park").await, "closed");
        assert_eq!(status_of(&pool, "decisions", "stale-park-t2").await, "open");
        let tree: Option<String> =
            sqlx::query_scalar("SELECT tree_id FROM decisions WHERE id = 'stale-park-t2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(tree.as_deref(), Some("t2"));
        assert_eq!(run_rules(&pool, true).await.unwrap().total_closed(), 0);
    }

    #[tokio::test]
    async fn free_text_is_read_only_in_the_backlog_cleanup() {
        let pool = crate::testdb::fresh_pool().await;
        raw_decision(
            &pool,
            "d-a",
            Some("t"),
            "n",
            "Tree t9 (g) has had only parked branches",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "d-b",
            Some("t"),
            "n",
            "Tree t9 (g) has had only parked branches",
            "2026-10-02T00:00:00+00:00",
        )
        .await;
        // Not told by the emitter and not asked for the cleanup: the two are plain copies by text.
        let live = run_rules(&pool, false).await.unwrap();
        assert!(!live.closed.contains_key("stale_park"));
        assert_eq!(live.closed.get("duplicate"), Some(&1));
    }

    #[tokio::test]
    async fn conflicts_and_infra_gates_are_counted_and_left_open() {
        let pool = crate::testdb::fresh_pool().await;
        raw_decision(
            &pool,
            "d-c",
            Some("t"),
            "n",
            "x",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "d-i",
            Some("t"),
            "n2",
            "y",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        set_cause(&pool, "d-c", &Cause::QueueLandConflict)
            .await
            .unwrap();
        set_cause(&pool, "d-i", &Cause::InfraGate).await.unwrap();
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.total_closed(), 0);
        assert_eq!(report.skipped.get("queue_land_conflict"), Some(&1));
        assert_eq!(report.skipped.get("infra_gate"), Some(&1));
        assert_eq!(status_of(&pool, "decisions", "d-c").await, "open");
        assert_eq!(status_of(&pool, "decisions", "d-i").await, "open");
    }

    #[tokio::test]
    async fn tree_decision_copies_close_as_closed_never_obsolete() {
        let pool = crate::testdb::fresh_pool().await;
        raw_decision(
            &pool,
            "d-1",
            Some("t"),
            "n",
            "Pick one?",
            "2026-10-01T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "d-2",
            Some("t"),
            "n",
            "pick one",
            "2026-10-02T00:00:00+00:00",
        )
        .await;
        raw_decision(
            &pool,
            "d-3",
            Some("t"),
            "other",
            "Pick one?",
            "2026-10-03T00:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), Some(&1));
        assert_eq!(status_of(&pool, "decisions", "d-2").await, "closed");
        assert_eq!(status_of(&pool, "decisions", "d-3").await, "open");
    }

    async fn raw_null_tree(pool: &SqlitePool, id: &str, text: &str, at: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, question, origin, at, status) \
             VALUES (?, ?, 'agent', ?, 'open')",
        )
        .bind(id)
        .bind(text)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn duplicate_decisions_differing_only_in_digits_or_hashes_collapse() {
        let pool = crate::testdb::fresh_pool().await;
        let text = |n: u32| {
            format!(
                "Ticket #{n} direct-write:master master advanced outside the queue through NUCLEOS_ALLOW_DIRECT"
            )
        };
        raw_null_tree(&pool, "ticket-253", &text(253), "2026-12-01T00:00:00+00:00").await;
        raw_null_tree(&pool, "ticket-254", &text(254), "2026-12-01T01:00:00+00:00").await;
        raw_null_tree(&pool, "ticket-255", &text(255), "2026-12-01T02:00:00+00:00").await;
        raw_null_tree(
            &pool,
            "d-1",
            "Merge abcdef1234 into master?",
            "2026-12-01T03:00:00+00:00",
        )
        .await;
        raw_null_tree(
            &pool,
            "d-2",
            "Merge 0123456789ab into master?",
            "2026-12-01T04:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), Some(&3));
        assert_eq!(status_of(&pool, "decisions", "ticket-255").await, "open");
        assert_eq!(status_of(&pool, "decisions", "ticket-254").await, "closed");
        assert_eq!(status_of(&pool, "decisions", "ticket-253").await, "closed");
        let of: Option<String> =
            sqlx::query_scalar("SELECT duplicate_of FROM decisions WHERE id = 'ticket-253'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(of.as_deref(), Some("ticket-255"));
        assert_eq!(status_of(&pool, "decisions", "d-1").await, "open");
        assert_eq!(status_of(&pool, "decisions", "d-2").await, "closed");
        reopen(&pool, "ticket-253", "owner").await.unwrap();
        assert_eq!(status_of(&pool, "decisions", "ticket-253").await, "open");
    }

    #[tokio::test]
    async fn decisions_with_different_words_do_not_collapse_after_masking() {
        let pool = crate::testdb::fresh_pool().await;
        raw_null_tree(
            &pool,
            "ticket-1",
            "Ticket #1 needs a retry",
            "2026-12-01T00:00:00+00:00",
        )
        .await;
        raw_null_tree(
            &pool,
            "ticket-2",
            "Ticket #2 needs a rollback",
            "2026-12-01T01:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), None);
        assert_eq!(status_of(&pool, "decisions", "ticket-1").await, "open");
        assert_eq!(status_of(&pool, "decisions", "ticket-2").await, "open");
    }

    #[tokio::test]
    async fn decisions_of_different_kinds_do_not_collapse() {
        let pool = crate::testdb::fresh_pool().await;
        raw_null_tree(
            &pool,
            "ticket-7",
            "Item 7 needs a look",
            "2026-12-01T00:00:00+00:00",
        )
        .await;
        raw_null_tree(
            &pool,
            "d-7",
            "Item 8 needs a look",
            "2026-12-01T01:00:00+00:00",
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("duplicate"), None);
        assert_eq!(status_of(&pool, "decisions", "ticket-7").await, "open");
        assert_eq!(status_of(&pool, "decisions", "d-7").await, "open");
    }

    #[tokio::test]
    async fn reopen_restores_the_row_and_a_rule_does_not_close_it_again() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let q = add_question(&pool, &id, "Q?").await.unwrap();
        sqlx::query("UPDATE specs SET status = 'done' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        run_rules(&pool, false).await.unwrap();
        reopen(&pool, &q, "owner").await.unwrap();
        assert_eq!(status_of(&pool, "spec_questions", &q).await, "open");
        let rows = list_owner_decisions(&pool).await.unwrap();
        assert_eq!(rows[0].triage.reopened_by.as_deref(), Some("owner"));
        assert!(rows[0].triage.closed_reason.is_none());
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
        assert!(matches!(
            reopen(&pool, &q, "owner").await,
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            reopen(&pool, "sq-missing", "owner").await,
            Err(StoreError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_waits_for_close_records_its_reason_and_reopen_reverts_it() {
        let pool = crate::testdb::fresh_pool().await;
        raw_decision(
            &pool,
            "d-w",
            Some("t-1"),
            "n-1",
            "blocked",
            "2026-12-01T00:00:00Z",
        )
        .await;
        let cause = Cause::WaitsFor {
            sibling: "db".to_owned(),
        };
        assert_eq!(cause.reason(), Reason::WaitsForSibling);
        set_cause(&pool, "d-w", &cause).await.unwrap();
        let stored: String = sqlx::query_scalar("SELECT cause FROM decisions WHERE id = 'd-w'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Cause>(&stored).unwrap(),
            cause,
            "the cause round-trips through its column"
        );

        assert!(
            close_decision_by_rule(&pool, "waits-for-t-1", "d-w", Reason::WaitsForSibling)
                .await
                .unwrap()
        );
        let (status, reason, by): (String, String, String) = sqlx::query_as(
            "SELECT status, closed_reason, closed_by FROM decisions WHERE id = 'd-w'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (status.as_str(), reason.as_str(), by.as_str()),
            ("closed", "waits_for_sibling", "rule:waits_for_sibling")
        );
        assert!(
            !close_decision_by_rule(&pool, "waits-for-t-1", "d-w", Reason::WaitsForSibling)
                .await
                .unwrap(),
            "a closed row is not closed twice"
        );

        reopen(&pool, "d-w", "owner").await.unwrap();
        assert_eq!(status_of(&pool, "decisions", "d-w").await, "open");
        assert!(
            !close_decision_by_rule(&pool, "waits-for-t-1", "d-w", Reason::WaitsForSibling)
                .await
                .unwrap(),
            "a rule never closes what the owner reopened"
        );
    }

    #[tokio::test]
    async fn the_default_list_hides_triage_and_closed_but_a_status_filter_shows_triage() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let shown = add_question(&pool, &id, "Shown?").await.unwrap();
        let hidden = add_question(&pool, &id, "Hidden?").await.unwrap();
        sqlx::query("UPDATE spec_questions SET status = 'triage' WHERE id = ?")
            .bind(&hidden)
            .execute(&pool)
            .await
            .unwrap();
        let listed = list_owner_decisions(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, shown);
        let triage = list_owner_decisions_filtered(
            &pool,
            &DecisionFilter {
                status: Some("triage".to_owned()),
                ..DecisionFilter::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(triage.len(), 1);
        assert_eq!(triage[0].id, hidden);
    }

    #[tokio::test]
    async fn the_spec_transition_closes_its_open_questions_through_set_status() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec(&pool, "a.md").await;
        let q = add_question(&pool, &id, "Q?").await.unwrap();
        store::set_status(&pool, &id, SpecStatus::Blocked, None)
            .await
            .unwrap();
        assert_eq!(status_of(&pool, "spec_questions", &q).await, "open");
        store::set_status(&pool, &id, SpecStatus::Abandoned, Some("dropped"))
            .await
            .unwrap();
        assert_eq!(status_of(&pool, "spec_questions", &q).await, "closed");
        let reason: Option<String> =
            sqlx::query_scalar("SELECT closed_reason FROM spec_questions WHERE id = ?")
                .bind(&q)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("spec_abandoned"));
    }
}
