//! Decisions a tree job asks its owner for: parking a branch on a question, and resuming it from
//! the answer. Each one is a row of `decisions`.
//!
//! `answer` only moves state: relaunching the node of a resumed branch is `open::answer_and_relaunch`,
//! which every entry point that answers a decision calls. Both `park` and `answer` hold the job's
//! lock (`http::job_lock`) while they read and write its manifest.
//!
//! `park` writes its own `work_tree_parked` line. `announce_close` in `http/nodes.rs` writes one
//! for every node that closes `blocked`, so a caller of `park` must not also close that branch's
//! node as `blocked`: the feed would say it twice.

use std::fmt;

use chrono::{SecondsFormat, Utc};
use rand::RngExt;
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

use super::engine::{self, apply_transition};
use super::model::{Branch, Manifest};
use super::store::{self, StoreError};

/// How long an obsolete decision keeps suppressing the identical root question.
const OBSOLETE_SUPPRESS_MINUTES: i64 = 10;
pub const STATUS_OPEN: &str = "open";
pub const STATUS_ANSWERED: &str = "answered";
/// A question closed without an answer because it no longer applies; see `mark_obsolete`.
pub const STATUS_OBSOLETE: &str = "obsolete";
/// The `origin` of a row until somebody answers it, when the answering channel takes over.
pub const ORIGIN_AGENT: &str = "agent";
/// The `origin` of a decision a conductor session answered through the `decision_answer` MCP tool,
/// distinct from the shell (`shell`), the owner and the `auto_default` timer.
pub const ORIGIN_CONDUCTOR: &str = "conductor";

const PARKED: &str = "parked";
const FEED_KIND: &str = "work_tree_parked";

/// One row of `decisions`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, sqlx::FromRow)]
pub struct Decision {
    pub id: String,
    pub tree_id: Option<String>,
    pub node_id: Option<String>,
    pub question: String,
    pub answer: Option<String>,
    pub origin: Option<String>,
    /// RFC 3339 text: the time of the question until there is an answer, then of the answer.
    /// Use `created_at` for when the question was opened.
    pub at: String,
    pub status: String,
    /// The class a triage run gave it (`noise`, `technical`, `owner`, or `unclassified`); `None`
    /// while pending. Absent from the narrower SELECTs, hence the default.
    #[sqlx(default)]
    pub triage_class: Option<String>,
    /// What the triage run proposed. Only ever a proposal: nothing applies it.
    #[sqlx(default)]
    pub proposed_answer: Option<String>,
    /// RFC 3339 text: when the question was opened; an answer never changes it. `None` for a row
    /// answered before the column existed.
    #[sqlx(default)]
    pub created_at: Option<String>,
    /// RFC 3339 text: when it was answered; `None` while open. Who answered is `origin`.
    #[sqlx(default)]
    pub answered_at: Option<String>,
}

/// Origins that never stand for the owner: the row's own default until somebody answers, and the
/// automatic channels (the driver, the tree's orchestrator, the `auto_default` timer, a conflict
/// resolver, the judge).
const NON_OWNER_ORIGINS: &[&str] = &[
    ORIGIN_AGENT,
    "auto",
    "driver",
    "auto_default",
    "resolver",
    "judge",
];

/// THE predicate for "the owner answered": only a row that is `answered` by a human channel (the
/// shell, the `decision_answer` MCP tool, the owner, telegram…) may hand an attempt ladder back as
/// a fresh allowance. An open, obsolete (stale or superseded) or deleted decision, and one answered
/// automatically, leave every ladder counter where it was. Every reset on a decision's status goes
/// through here.
pub fn is_owner_answer(decision: &Decision) -> bool {
    decision.status == STATUS_ANSWERED
        && decision
            .origin
            .as_deref()
            .map(str::trim)
            .is_some_and(|origin| !origin.is_empty() && !NON_OWNER_ORIGINS.contains(&origin))
}

/// [`is_owner_answer`] for the decision `id`; a decision that is gone is not an owner's answer.
pub async fn owner_answered(pool: &SqlitePool, id: &str) -> Result<bool, String> {
    let found: Option<Decision> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, answer, origin, at, status FROM decisions \
         WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(found.as_ref().is_some_and(is_owner_answer))
}

/// The `seq` of the node's latest `decision-<id>` launch whose decision the owner really answered,
/// or 0. A launch an automatic answer, a stale decision or a deleted one started is skipped: the
/// attempt ladders count the links after this seq.
pub async fn last_owner_answer_seq(pool: &SqlitePool, node_id: &str) -> Result<i64, String> {
    let launches: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, key FROM tree_launches WHERE node_id = ? AND key LIKE 'decision-%' \
         ORDER BY seq DESC",
    )
    .bind(node_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for (seq, key) in launches {
        if let Some(id) = key.strip_prefix("decision-")
            && owner_answered(pool, id).await?
        {
            return Ok(seq);
        }
    }
    Ok(0)
}

/// How many of the node's links keyed `<prefix>…` came after the owner's last real answer, the
/// link `key` being replayed excluded: what an attempt ladder has already spent since then.
pub async fn links_since_owner_answer(
    pool: &SqlitePool,
    node_id: &str,
    prefix: &str,
    key: &str,
) -> Result<i64, String> {
    let since = last_owner_answer_seq(pool, node_id).await?;
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_launches \
         WHERE node_id = ? AND key LIKE ? AND key <> ? AND seq > ?",
    )
    .bind(node_id)
    .bind(format!("{prefix}%"))
    .bind(key)
    .bind(since)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

#[derive(Debug)]
pub enum DecisionError {
    /// No row has this decision id.
    NotFound(String),
    /// The decision has its answer, which stays.
    AlreadyDecided(String),
    /// The tree or node given to `park` has no branch to park.
    NoBranch(String),
    /// The answer asks for something this decision cannot do, such as widening the paths of a
    /// branch that is not parked on a fence refusal. Nothing was written.
    Invalid(String),
    Engine(engine::EngineError),
    Store(StoreError),
    Db(sqlx::Error),
}

impl fmt::Display for DecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecisionError::NotFound(id) => write!(f, "decision {id} not found"),
            DecisionError::AlreadyDecided(id) => write!(f, "decision {id} is already answered"),
            DecisionError::NoBranch(reason) => write!(f, "no branch to park: {reason}"),
            DecisionError::Invalid(reason) => write!(f, "invalid answer: {reason}"),
            DecisionError::Engine(error) => write!(f, "{error}"),
            DecisionError::Store(error) => write!(f, "{error}"),
            DecisionError::Db(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for DecisionError {}

impl From<engine::EngineError> for DecisionError {
    fn from(error: engine::EngineError) -> Self {
        DecisionError::Engine(error)
    }
}

impl From<StoreError> for DecisionError {
    fn from(error: StoreError) -> Self {
        DecisionError::Store(error)
    }
}

impl From<sqlx::Error> for DecisionError {
    fn from(error: sqlx::Error) -> Self {
        DecisionError::Db(error)
    }
}

macro_rules! select_decisions {
    ($tail:literal) => {
        concat!(
            "SELECT id, tree_id, node_id, question, answer, origin, at, status, triage_class, \
             proposed_answer, created_at, answered_at FROM decisions ",
            $tail
        )
    };
}

/// Whole seconds and `+00:00`, the form the manifest's own times take.
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Short and without whitespace, because the owner types it after `/decide`.
fn new_id() -> String {
    format!("d-{:08x}", rand::rng().random::<u32>())
}

fn branch_of_node<'a>(manifest: &'a mut Manifest, node_id: &str) -> Option<&'a mut Branch> {
    manifest
        .branches
        .values_mut()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
}

/// `store::update` takes the pool, and these writes share a transaction with the decision's row.
/// `state` is left out: neither `park` nor `answer` changes the job's own state.
async fn write_manifest(
    conn: &mut SqliteConnection,
    tree_id: &str,
    manifest: &str,
    updated_at: &str,
) -> Result<(), DecisionError> {
    super::store::record_branches(conn, tree_id, manifest, "decision").await?;
    let updated = sqlx::query("UPDATE tree_jobs SET manifest = ?, updated_at = ? WHERE id = ?")
        .bind(manifest)
        .bind(updated_at)
        .bind(tree_id)
        .execute(conn)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(StoreError::NotFound(tree_id.to_owned()).into());
    }
    Ok(())
}

/// Parks the branch behind `node_id` on `question`: the open decision, the branch's move to
/// `parked` and the feed line land together or not at all, and a refusal writes nothing.
pub async fn park(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<Decision, DecisionError> {
    park_inner(pool, tree_id, node_id, question, None).await
}

/// [`park`] storing `payload` (the JSON of a Waiting payload) on the decision. A reopened decision
/// has its payload rewritten, so the old evidence never outlives the question it belonged to.
pub async fn park_with_payload(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    payload: &str,
) -> Result<Decision, DecisionError> {
    park_inner(pool, tree_id, node_id, question, Some(payload)).await
}

async fn park_inner(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    payload: Option<&str>,
) -> Result<Decision, DecisionError> {
    // The manifest is read and written whole, so a handler that changes it holds the job's lock.
    let lock = super::http::job_lock(tree_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, tree_id).await? else {
        return Err(DecisionError::NoBranch(format!(
            "tree job {tree_id} not found"
        )));
    };
    let Some(branch) = branch_of_node(&mut job.manifest, node_id) else {
        return Err(DecisionError::NoBranch(format!(
            "node {node_id} tops no branch of tree job {tree_id}"
        )));
    };
    let prev_state = branch.state.clone();
    apply_transition(branch, PARKED)?;
    // A fence refusal the owner already answered once asks again on the same decision.
    let reused = match branch
        .extra
        .get(super::path_fence::DECISION)
        .and_then(Value::as_str)
    {
        Some(id) => {
            let row: Option<Decision> = sqlx::query_as(select_decisions!("WHERE id = ?"))
                .bind(id)
                .fetch_optional(pool)
                .await?;
            row.map(|row| row.id)
        }
        None => None,
    };
    let opened = now();
    let decision = Decision {
        id: reused.clone().unwrap_or_else(new_id),
        tree_id: Some(tree_id.to_owned()),
        node_id: Some(node_id.to_owned()),
        question: question.to_owned(),
        answer: None,
        origin: Some(ORIGIN_AGENT.to_owned()),
        at: opened.clone(),
        status: STATUS_OPEN.to_owned(),
        triage_class: None,
        proposed_answer: None,
        created_at: Some(opened),
        answered_at: None,
    };
    branch.park = Some(json!({ "prev_state": prev_state, "decision_id": decision.id }));
    // The tail is the wording of `work_nodes::feed_line`, whose `blocked` lines this one joins.
    let line = format!(
        "{}: blocked — branch {}, decision {} — precisa de: {question}",
        job.goal, branch.name, decision.id
    );
    let manifest = serde_json::to_string(&job.manifest).map_err(StoreError::from)?;

    // Nothing below may ask the pool for a connection while `tx` holds one.
    let mut tx = pool.begin().await?;
    if reused.is_some() {
        sqlx::query(
            "UPDATE decisions SET question = ?, answer = NULL, origin = ?, at = ?, status = ?,
                                  created_at = ?, answered_at = NULL, payload = ?
             WHERE id = ?",
        )
        .bind(&decision.question)
        .bind(&decision.origin)
        .bind(&decision.at)
        .bind(&decision.status)
        .bind(&decision.created_at)
        .bind(payload)
        .bind(&decision.id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status, payload)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&decision.id)
        .bind(&decision.tree_id)
        .bind(&decision.node_id)
        .bind(&decision.question)
        .bind(&decision.answer)
        .bind(&decision.origin)
        .bind(&decision.at)
        .bind(&decision.status)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
    }
    write_manifest(&mut tx, tree_id, &manifest, &decision.at).await?;
    crate::feed::append_on(
        &mut tx,
        job.project_id.as_deref(),
        FEED_KIND,
        &line,
        None,
        None,
    )
    .await?;
    tx.commit().await?;
    crate::decision_events::kick::notify();
    // The parked branch gave up its slot, and this write did not go through `store::update`.
    crate::conductor::sweep::wake();
    journal_asked(pool, &decision).await;
    super::journal_facts::park(pool, node_id, &decision.id, question).await;
    // Still under the job's lock: the parked branch's gate must not stay queued.
    super::park_withdraw::sweep(pool, tree_id).await;
    Ok(decision)
}

/// The question with its digits removed: two questions that differ only in a count or a number
/// ("after 5 attempt(s)" against "after 6") are the same cause.
pub(super) fn cause_key(question: &str) -> String {
    question.chars().filter(|c| !c.is_ascii_digit()).collect()
}

/// The open decision of `node_id` in `tree_id` asking the same cause as `question`, if any. A
/// raise that finds one reuses it instead of inserting a twin.
pub(super) async fn open_twin(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<Option<Decision>, DecisionError> {
    let open: Vec<Decision> = sqlx::query_as(select_decisions!(
        "WHERE tree_id = ? AND node_id = ? AND status = ? ORDER BY at, rowid"
    ))
    .bind(tree_id)
    .bind(node_id)
    .bind(STATUS_OPEN)
    .fetch_all(pool)
    .await?;
    let key = cause_key(question);
    Ok(open.into_iter().find(|row| cause_key(&row.question) == key))
}

/// Opens a decision for the owner without parking anyone: the open row and one `work_tree_parked`
/// feed line land together, and no branch or manifest moves. For a start the disk refused, which
/// the driver retries by itself: the caller keeps working, and the question only tells the owner
/// why the branch waits. The caller records the returned id so it asks once. It takes no job lock,
/// so it may run under one.
pub async fn ask_pending(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<Decision, DecisionError> {
    ask_pending_with_id(pool, tree_id, node_id, question, &new_id()).await
}

/// [`ask_pending`] under a caller-chosen `id`, insert-or-ignore: when the node already has an open
/// decision for the same cause, that one is returned and nothing is written. When a row with this id exists
/// already (an earlier ask whose id never reached the caller's record), nothing is written, no
/// feed line is added, and the returned decision carries the id with this call's fields.
pub(crate) async fn ask_pending_with_id(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    id: &str,
) -> Result<Decision, DecisionError> {
    ask_pending_inner(pool, tree_id, node_id, question, id, None).await
}

/// [`ask_pending_with_id`] storing `payload` on the new row. A twin or an existing id is returned
/// untouched: its stored payload is not rewritten.
#[allow(dead_code)] // the producers of chunk 3b call it
pub(super) async fn ask_pending_with_payload(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    id: &str,
    payload: &str,
) -> Result<Decision, DecisionError> {
    ask_pending_inner(pool, tree_id, node_id, question, id, Some(payload)).await
}

async fn ask_pending_inner(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    id: &str,
    payload: Option<&str>,
) -> Result<Decision, DecisionError> {
    let Some(job) = store::load(pool, tree_id).await? else {
        return Err(DecisionError::NoBranch(format!(
            "tree job {tree_id} not found"
        )));
    };
    if let Some(twin) = open_twin(pool, tree_id, node_id, question).await? {
        return Ok(twin);
    }
    let opened = now();
    let decision = Decision {
        id: id.to_owned(),
        tree_id: Some(tree_id.to_owned()),
        node_id: Some(node_id.to_owned()),
        question: question.to_owned(),
        answer: None,
        origin: Some(ORIGIN_AGENT.to_owned()),
        at: opened.clone(),
        status: STATUS_OPEN.to_owned(),
        triage_class: None,
        proposed_answer: None,
        created_at: Some(opened),
        answered_at: None,
    };
    let line = format!(
        "{}: waiting — node {node_id}, decision {} — {question}",
        job.goal, decision.id
    );

    // Nothing below may ask the pool for a connection while `tx` holds one.
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO decisions (id, tree_id, node_id, question, answer, origin, at, status, payload)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&decision.id)
    .bind(&decision.tree_id)
    .bind(&decision.node_id)
    .bind(&decision.question)
    .bind(&decision.answer)
    .bind(&decision.origin)
    .bind(&decision.at)
    .bind(&decision.status)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(decision);
    }
    crate::feed::append_on(
        &mut tx,
        job.project_id.as_deref(),
        FEED_KIND,
        &line,
        None,
        None,
    )
    .await?;
    tx.commit().await?;
    crate::decision_events::kick::notify();
    journal_asked(pool, &decision).await;
    Ok(decision)
}

/// Opens a decision that belongs to no tree job (`tree_id` and `node_id` NULL), e.g. a ticket the
/// launch cap parked: the open row and one `work_tree_parked` feed line land together. The caller
/// picks `id`, insert-or-ignore: asked again under the same id, nothing is written, no feed line is
/// added, and the stored decision is returned as it is (open or already answered).
pub async fn ask_ownerless(
    pool: &SqlitePool,
    id: &str,
    question: &str,
) -> Result<Decision, DecisionError> {
    ask_ownerless_inner(pool, id, question, None).await
}

/// [`ask_ownerless`] storing `payload` on the new row (an existing id keeps its own payload).
pub async fn ask_ownerless_with_payload(
    pool: &SqlitePool,
    id: &str,
    question: &str,
    payload: &str,
) -> Result<Decision, DecisionError> {
    ask_ownerless_inner(pool, id, question, Some(payload)).await
}

async fn ask_ownerless_inner(
    pool: &SqlitePool,
    id: &str,
    question: &str,
    payload: Option<&str>,
) -> Result<Decision, DecisionError> {
    let opened = now();
    let decision = Decision {
        id: id.to_owned(),
        tree_id: None,
        node_id: None,
        question: question.to_owned(),
        answer: None,
        origin: Some(ORIGIN_AGENT.to_owned()),
        at: opened.clone(),
        status: STATUS_OPEN.to_owned(),
        triage_class: None,
        proposed_answer: None,
        created_at: Some(opened),
        answered_at: None,
    };
    let line = format!("decision {} — {question}", decision.id);

    // Nothing below may ask the pool for a connection while `tx` holds one.
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO decisions (id, tree_id, node_id, question, answer, origin, at, status, payload)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&decision.id)
    .bind(&decision.tree_id)
    .bind(&decision.node_id)
    .bind(&decision.question)
    .bind(&decision.answer)
    .bind(&decision.origin)
    .bind(&decision.at)
    .bind(&decision.status)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        let existing: Option<Decision> = sqlx::query_as(select_decisions!("WHERE id = ?"))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        return existing.ok_or_else(|| DecisionError::NotFound(id.to_owned()));
    }
    crate::feed::append_on(&mut tx, None, FEED_KIND, &line, None, None).await?;
    tx.commit().await?;
    crate::decision_events::kick::notify();
    Ok(decision)
}

/// `manifest.extra` key naming the decision a root without a branch waits on: `{ "decision_id" }`.
/// `relaunch::node_waiting_on` reads it, so only this decision's answer restarts the root.
pub(super) const ROOT_PARK_KEY: &str = "root_park";

/// Parks the branch behind `node_id`, or, when `node_id` is the job's root, which tops no branch,
/// asks the owner on the root itself (see [`ask_root`]). `None`, writing nothing, when the branch
/// behind `node_id` is already parked, and when the root already waits.
pub(super) async fn park_or_ask(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<Option<Decision>, DecisionError> {
    let loaded = store::load(pool, tree_id).await?;
    if let Some(job) = &loaded {
        let is_root = job.root_node_id == node_id;
        // A root whose branch ended (merged/dropped/done) still has to be asked: nothing else
        // would ever clear its land attempts. A parked branch already waits.
        if job.manifest.branches.values().any(|branch| {
            branch.node_id.as_deref() == Some(node_id)
                && (branch.state == PARKED
                    || (!is_root && matches!(branch.state.as_str(), "merged" | "dropped" | "done")))
        }) {
            return Ok(None);
        }
    }
    if let Some(job) = loaded
        && job.root_node_id == node_id
        && !job.manifest.branches.values().any(|branch| {
            branch.node_id.as_deref() == Some(node_id)
                && !matches!(branch.state.as_str(), "merged" | "dropped" | "done")
        })
    {
        return ask_root(pool, tree_id, node_id, question).await;
    }
    park(pool, tree_id, node_id, question).await.map(Some)
}

/// Opens a decision on the job's root: the row, the `root_park` record and the feed line land
/// together. No branch moves and the job's state is untouched, so the job stays unfinished and its
/// landing waits (the root is not `done`). `None`, writing nothing, while the root has an open
/// decision: a root that stays blocked is asked about once.
async fn ask_root(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<Option<Decision>, DecisionError> {
    ask_root_inner(pool, tree_id, node_id, question, None).await
}

/// [`ask_root`] storing `payload` on the new row.
#[allow(dead_code)] // the producers of chunk 3b call it
pub(super) async fn ask_root_with_payload(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    payload: &str,
) -> Result<Option<Decision>, DecisionError> {
    ask_root_inner(pool, tree_id, node_id, question, Some(payload)).await
}

async fn ask_root_inner(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    payload: Option<&str>,
) -> Result<Option<Decision>, DecisionError> {
    let lock = super::http::job_lock(tree_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, tree_id).await? else {
        return Err(DecisionError::NoBranch(format!(
            "tree job {tree_id} not found"
        )));
    };
    if job.root_node_id != node_id {
        return Err(DecisionError::NoBranch(format!(
            "node {node_id} is not the root of tree job {tree_id}"
        )));
    }
    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ? AND status = ?")
            .bind(node_id)
            .bind(STATUS_OPEN)
            .fetch_one(pool)
            .await?;
    if waiting > 0 {
        return Ok(None);
    }
    // Defense in depth: when the node's latest decision is this same question, closed as
    // obsolete within the last `OBSOLETE_SUPPRESS_MINUTES`, asking again would only mint it anew
    // for the sweep to close. A decision has no close timestamp, so `at` (its creation time) is
    // what the window measures; an older one no longer suppresses, so a root that is still blocked
    // is asked about again.
    let latest: Option<(String, String, String)> = sqlx::query_as(
        "SELECT question, status, at FROM decisions WHERE node_id = ? ORDER BY at DESC, rowid DESC LIMIT 1",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await?;
    let window_start = Utc::now() - chrono::Duration::minutes(OBSOLETE_SUPPRESS_MINUTES);
    if latest.is_some_and(|(q, status, at)| {
        cause_key(&q) == cause_key(question)
            && (status == STATUS_OBSOLETE || status == "closed")
            && chrono::DateTime::parse_from_rfc3339(&at)
                .is_ok_and(|created| created.with_timezone(&Utc) > window_start)
    }) {
        return Ok(None);
    }
    let opened = now();
    let decision = Decision {
        id: new_id(),
        tree_id: Some(tree_id.to_owned()),
        node_id: Some(node_id.to_owned()),
        question: question.to_owned(),
        answer: None,
        origin: Some(ORIGIN_AGENT.to_owned()),
        at: opened.clone(),
        status: STATUS_OPEN.to_owned(),
        triage_class: None,
        proposed_answer: None,
        created_at: Some(opened),
        answered_at: None,
    };
    job.manifest.extra.insert(
        ROOT_PARK_KEY.to_owned(),
        json!({ "decision_id": decision.id }),
    );
    let line = format!(
        "{}: blocked — root, decision {} — precisa de: {question}",
        job.goal, decision.id
    );
    // The same cause asked of this tree within the hour is already on the feed: no second line.
    let announced = recently_asked(pool, tree_id, question).await?;
    let manifest = serde_json::to_string(&job.manifest).map_err(StoreError::from)?;

    // Nothing below may ask the pool for a connection while `tx` holds one.
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status, payload)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&decision.id)
    .bind(&decision.tree_id)
    .bind(&decision.node_id)
    .bind(&decision.question)
    .bind(&decision.answer)
    .bind(&decision.origin)
    .bind(&decision.at)
    .bind(&decision.status)
    .bind(payload)
    .execute(&mut *tx)
    .await?;
    write_manifest(&mut tx, tree_id, &manifest, &decision.at).await?;
    if !announced {
        crate::feed::append_on(
            &mut tx,
            job.project_id.as_deref(),
            FEED_KIND,
            &line,
            None,
            None,
        )
        .await?;
    }
    tx.commit().await?;
    crate::decision_events::kick::notify();
    journal_asked(pool, &decision).await;
    Ok(Some(decision))
}

/// Minutes during which one cause asked of one tree is announced once.
pub(super) const ANNOUNCE_DEDUP_MINUTES: i64 = 60;

/// Whether `tree_id` already has a decision of the same cause (see [`cause_key`]) created within
/// the last [`ANNOUNCE_DEDUP_MINUTES`], whatever its status: its line is on the feed already.
async fn recently_asked(
    pool: &SqlitePool,
    tree_id: &str,
    question: &str,
) -> Result<bool, DecisionError> {
    let since = Utc::now() - chrono::Duration::minutes(ANNOUNCE_DEDUP_MINUTES);
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT question, at FROM decisions WHERE tree_id = ? ORDER BY at DESC LIMIT 200",
    )
    .bind(tree_id)
    .fetch_all(pool)
    .await?;
    let key = cause_key(question);
    Ok(rows.into_iter().any(|(q, at)| {
        cause_key(&q) == key
            && chrono::DateTime::parse_from_rfc3339(&at)
                .is_ok_and(|created| created.with_timezone(&Utc) > since)
    }))
}

/// Journals that a decision was parked for an answer (a node's own, when it has one). Best effort.
async fn journal_asked(pool: &SqlitePool, decision: &Decision) {
    if let Some(node_id) = decision.node_id.as_deref() {
        crate::tree_journal::facts_runs::decision_asked(
            pool,
            node_id,
            &decision.id,
            &decision.question,
        )
        .await;
    }
}

/// Journals who answered a decision, by the origin the store recorded. Best effort.
async fn journal_answered(pool: &SqlitePool, decision: &Decision, origin: &str, text: &str) {
    if let Some(node_id) = decision.node_id.as_deref() {
        let facts = crate::tree_journal::facts_runs::decision_answered;
        facts(pool, node_id, &decision.id, origin, text).await;
    }
}

/// Records the answer and, when the branch still waits on this very decision, puts it back in the
/// state it parked from. The first answer stays: a second one is refused and changes nothing.
///
/// A decision whose tree, branch or park record has moved on is still answered, and only its row
/// changes: otherwise it would stay open for good, with nothing left that could close it.
pub async fn answer(
    pool: &SqlitePool,
    decision_id: &str,
    text: &str,
    origin: &str,
) -> Result<Decision, DecisionError> {
    answer_widening(pool, decision_id, text, origin, None)
        .await
        .map(|(decision, _)| decision)
}

/// [`answer`] for a decision that may be a path-fence refusal. When the branch waits on a fence
/// refusal and the owner widens (`widen` lists the paths to add, or the text starts with `widen`,
/// which adds exactly the files the refusal names), the branch's paths grow by those and the
/// refusal is cleared; the second element is then the paths added. Any other answer to a fence
/// refusal widens nothing and remembers the decision, so a repeated refusal reuses its id.
/// `widen` on a decision that is not a fence refusal is refused with nothing written.
pub async fn answer_widening(
    pool: &SqlitePool,
    decision_id: &str,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
) -> Result<(Decision, Option<Vec<String>>), DecisionError> {
    record_answer(pool, decision_id, text, origin, widen, false).await
}

/// [`answer_widening`]; with `queue_if_full`, for a caller that will start the node again, a branch
/// no slot is free for stays parked with the answer queued on it (`resume_queue`).
pub(super) async fn record_answer(
    pool: &SqlitePool,
    decision_id: &str,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
    queue_if_full: bool,
) -> Result<(Decision, Option<Vec<String>>), DecisionError> {
    let found: Option<Decision> = sqlx::query_as(select_decisions!("WHERE id = ?"))
        .bind(decision_id)
        .fetch_optional(pool)
        .await?;
    let Some(mut decision) = found else {
        return Err(DecisionError::NotFound(decision_id.to_owned()));
    };
    if decision.status != STATUS_OPEN {
        return Err(DecisionError::AlreadyDecided(decision_id.to_owned()));
    }
    // Held from here to the commit: `resumed_manifest` reads the manifest the commit writes back,
    // and a transition or a `park` landing in between would be lost.
    let lock = decision.tree_id.as_deref().map(super::http::job_lock);
    let _guard = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    // A paused landing's question: only the owner's `approve` or `reject` is written.
    let land = super::land_owner::check_answer(pool, &decision, text, origin, widen).await?;
    let at = now();
    let (mut resumed, widened) =
        resumed_manifest(pool, &decision, text, origin, widen, &at).await?;
    // A widening goes back to the merge and starts no agent. `admission` is held to the commit.
    let (mut held, mut admission) = (false, None);
    if queue_if_full
        && widened.is_none()
        && let Some(tree_id) = decision.tree_id.as_deref()
        && let Some(node_id) = decision.node_id.as_deref()
        && let Some(manifest) = resumed.take()
    {
        let settled =
            super::resume_queue::settle(pool, tree_id, node_id, manifest, text, origin).await?;
        (resumed, held, admission) = (Some(settled.manifest), settled.held, settled.admission);
    }

    // Nothing below may ask the pool for a connection while `tx` holds one.
    let mut tx = pool.begin().await?;
    let claimed = sqlx::query(
        "UPDATE decisions SET answer = ?, origin = ?, at = ?, answered_at = ?, status = ?
         WHERE id = ? AND status = ?",
    )
    .bind(text)
    .bind(origin)
    .bind(&at)
    .bind(&at)
    .bind(STATUS_ANSWERED)
    .bind(decision_id)
    .bind(STATUS_OPEN)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        // Somebody answered between the read and this write.
        return Err(DecisionError::AlreadyDecided(decision_id.to_owned()));
    }
    if let (Some(tree_id), Some(manifest)) = (decision.tree_id.as_deref(), resumed.as_deref()) {
        write_manifest(&mut tx, tree_id, manifest, &at).await?;
    }
    tx.commit().await?;
    drop(admission);
    crate::decision_events::kick::notify();
    journal_answered(pool, &decision, origin, text).await;
    if resumed.is_some()
        && !held
        && let Some(node_id) = decision.node_id.as_deref()
    {
        super::journal_facts::unpark(pool, node_id, &decision.id, origin, text).await;
    }
    if let Some(paths) = widened.as_deref()
        && let Some(node_id) = decision.node_id.as_deref()
    {
        crate::tree_journal::facts_runs::widen_paths(
            pool,
            node_id,
            paths,
            crate::tree_journal::facts_runs::author_for_origin(origin),
        )
        .await;
    }
    if let Some((request, approve)) = land {
        super::land_owner::carry_out(pool, request, approve).await;
    }
    // "Allow <origin> in this project": the owner's yes is what adds the origin to the project's
    // list. A refusal, or any other decision, does nothing here.
    crate::browser::local_origins::on_answered(pool, decision_id, text).await;
    if decision.tree_id.is_some()
        && let Err(error) = crate::distill::enqueue_tree_parked_in(pool, decision_id).await
    {
        tracing::warn!(decision_id, %error, "distill: could not queue a parked tree decision");
    }
    // The branch this answer resumes is ready to move: wake the driver instead of leaving it to the
    // next tick.
    crate::conductor::sweep::wake();

    decision.answer = Some(text.to_owned());
    decision.origin = Some(origin.to_owned());
    decision.answered_at = Some(at.clone());
    decision.at = at;
    decision.status = STATUS_ANSWERED.to_owned();
    Ok((decision, widened))
}

/// Answers `decision_id` by dropping the branch parked on it: the `dropped` transition is applied,
/// the decision is closed as answered with `text`, and nothing is relaunched. A decision no branch
/// is parked on is refused with nothing written (`Invalid`).
pub async fn answer_dropping(
    pool: &SqlitePool,
    decision_id: &str,
    text: &str,
    origin: &str,
) -> Result<Decision, DecisionError> {
    let found: Option<Decision> = sqlx::query_as(select_decisions!("WHERE id = ?"))
        .bind(decision_id)
        .fetch_optional(pool)
        .await?;
    let Some(mut decision) = found else {
        return Err(DecisionError::NotFound(decision_id.to_owned()));
    };
    if decision.status != STATUS_OPEN {
        return Err(DecisionError::AlreadyDecided(decision_id.to_owned()));
    }
    let invalid = || {
        DecisionError::Invalid(
            "no branch is parked on this decision, so there is nothing to drop".to_owned(),
        )
    };
    let (Some(tree_id), Some(node_id)) = (decision.tree_id.clone(), decision.node_id.clone())
    else {
        return Err(invalid());
    };
    let lock = super::http::job_lock(&tree_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, &tree_id).await? else {
        return Err(invalid());
    };
    let Some(branch) = branch_of_node(&mut job.manifest, &node_id) else {
        return Err(invalid());
    };
    let parked_here = branch.state == PARKED
        && branch
            .park
            .as_ref()
            .and_then(|record| record.get("decision_id"))
            .and_then(Value::as_str)
            == Some(decision_id);
    if !parked_here {
        return Err(invalid());
    }
    apply_transition(branch, "dropped")?;
    // The last live branch dropped leaves nothing to land: the job finishes held, as the driver
    // would once its root reported, instead of staying open with its ticket claim for ever.
    let finished = super::driver::is_empty_tree(&job.manifest);
    let at = now();
    if finished {
        job.manifest.state = super::model::JOB_TERMINAL_STATE.to_owned();
        job.manifest
            .extra
            .insert("landing".to_owned(), Value::String("held".to_owned()));
        super::timing::stamp(&mut job.manifest, &at);
    }
    let manifest = serde_json::to_string(&job.manifest).map_err(StoreError::from)?;

    let mut tx = pool.begin().await?;
    let claimed = sqlx::query(
        "UPDATE decisions SET answer = ?, origin = ?, at = ?, answered_at = ?, status = ?
         WHERE id = ? AND status = ?",
    )
    .bind(text)
    .bind(origin)
    .bind(&at)
    .bind(&at)
    .bind(STATUS_ANSWERED)
    .bind(decision_id)
    .bind(STATUS_OPEN)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        return Err(DecisionError::AlreadyDecided(decision_id.to_owned()));
    }
    write_manifest(&mut tx, &tree_id, &manifest, &at).await?;
    if finished {
        sqlx::query("UPDATE tree_jobs SET state = ? WHERE id = ?")
            .bind(super::model::JOB_TERMINAL_STATE)
            .bind(&tree_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    crate::decision_events::kick::notify();
    // The dropped branch freed its room, and this write did not go through `store::update`.
    crate::conductor::sweep::wake();
    journal_answered(pool, &decision, origin, text).await;
    super::journal_facts::abandon_node(
        pool,
        &node_id,
        text,
        serde_json::json!({ "decision_id": decision_id, "origin": origin, "dropped": true }),
    )
    .await;
    // An earlier park of the same node may still be open: a dropped branch leaves none.
    super::obsolete::close_node_decisions_logged(pool, &tree_id, &node_id, "branch dropped").await;
    if finished {
        job.state = super::model::JOB_TERMINAL_STATE.to_owned();
        super::obsolete::close_tree_logged(pool, &tree_id, &super::obsolete::tree_end_reason(&job))
            .await;
        // A held `fix/ticket-N` tree gives ticket N back to the launcher.
        super::ticket_end::on_tree_held(pool, &job).await;
    }
    if let Err(error) = crate::distill::enqueue_tree_parked_in(pool, decision_id).await {
        tracing::warn!(decision_id, %error, "distill: could not queue a parked tree decision");
    }
    crate::conductor::sweep::wake();

    decision.answer = Some(text.to_owned());
    decision.origin = Some(origin.to_owned());
    decision.answered_at = Some(at.clone());
    decision.at = at;
    decision.status = STATUS_ANSWERED.to_owned();
    Ok(decision)
}

/// Closes an `open` decision as `obsolete`, recording why. Returns whether a row changed: only an
/// open row ever does, so a repeat call, an answered row or an unknown id is `false`. Never deletes
/// and never touches an answer.
pub async fn mark_obsolete(pool: &SqlitePool, id: &str, reason: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE decisions SET status = ?, obsolete_reason = ? WHERE id = ? AND status = ?",
    )
    .bind(STATUS_OBSOLETE)
    .bind(reason)
    .bind(id)
    .bind(STATUS_OPEN)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// What `text` asks of a fence park: widen by the files the refusal names (`None` when it asks for
/// nothing of the kind).
fn widens_by_text(text: &str) -> bool {
    text.trim()
        .get(..5)
        .is_some_and(|head| head.eq_ignore_ascii_case("widen"))
}

/// The paths to add to a branch parked on the fence refusal `refusal`, or `None` when this answer
/// does not widen. An explicit list is exactly what the owner sent; the text form is exactly the
/// files the refusal names. Never more.
fn paths_to_widen(
    widen: Option<&[String]>,
    text: &str,
    refusal: &str,
) -> Result<Option<Vec<String>>, DecisionError> {
    let named: Vec<String> = match widen {
        Some(list) => {
            let mut named: Vec<String> = Vec::new();
            for path in list {
                let path = path.trim();
                if path.is_empty() {
                    return Err(DecisionError::Invalid(
                        "widen_paths has an empty path".to_owned(),
                    ));
                }
                if !named.iter().any(|seen| seen == path) {
                    named.push(path.to_owned());
                }
            }
            if named.is_empty() {
                return Err(DecisionError::Invalid("widen_paths is empty".to_owned()));
            }
            named
        }
        None if widens_by_text(text) => super::path_fence::files_named_in(refusal),
        None => return Ok(None),
    };
    Ok((!named.is_empty()).then_some(named))
}

/// The manifest to write once `decision` is answered, or `None` when no branch waits on it, with
/// the paths the answer widened the branch by.
async fn resumed_manifest(
    pool: &SqlitePool,
    decision: &Decision,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
    at: &str,
) -> Result<(Option<String>, Option<Vec<String>>), DecisionError> {
    let nothing = |widen: Option<&[String]>| {
        match widen {
        Some(_) => Err(DecisionError::Invalid(
            "no branch is parked on a fence refusal for this decision, so there is nothing to widen"
                .to_owned(),
        )),
        None => Ok((None, None)),
    }
    };
    let (Some(tree_id), Some(node_id)) = (decision.tree_id.as_deref(), decision.node_id.as_deref())
    else {
        return nothing(widen);
    };
    let Some(mut job) = store::load(pool, tree_id).await? else {
        return nothing(widen);
    };
    let Some(branch) = branch_of_node(&mut job.manifest, node_id) else {
        return nothing(widen);
    };
    let Some(record) = branch.park.as_ref().filter(|_| branch.state == PARKED) else {
        return nothing(widen);
    };
    if record.get("decision_id").and_then(Value::as_str) != Some(decision.id.as_str()) {
        return nothing(widen);
    }
    let refusal = branch
        .extra
        .get(super::path_fence::REFUSAL)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut widened = None;
    match &refusal {
        None if widen.is_some() => {
            return Err(DecisionError::Invalid(
                "widen_paths only applies to a branch parked on a fence refusal".to_owned(),
            ));
        }
        None => {}
        Some(refusal) => {
            // A branch with no declared paths is not restricted, so there is nothing to widen.
            let added = if branch.paths.is_empty() {
                None
            } else {
                paths_to_widen(widen, text, refusal)?
            };
            branch.extra.remove(super::path_fence::REFUSAL);
            match &added {
                Some(added) => {
                    for path in added {
                        if !branch.paths.contains(path) {
                            branch.paths.push(path.clone());
                        }
                    }
                    let entry = json!({
                        "at": at,
                        "by": origin,
                        "paths": added,
                        "answer": text,
                        "decision": decision.id,
                    });
                    let log = branch
                        .extra
                        .entry("widened".to_owned())
                        .or_insert_with(|| json!([]));
                    if let Some(log) = log.as_array_mut() {
                        log.push(entry);
                    }
                    branch.extra.remove(super::path_fence::DECISION);
                    branch.extra.remove(super::path_fence::HEAD);
                }
                None => {
                    // Not a widen: the merge is retried on the current head, and a refusal again
                    // reopens this very decision.
                    branch.extra.insert(
                        super::path_fence::DECISION.to_owned(),
                        Value::from(decision.id.clone()),
                    );
                }
            }
            widened = added;
        }
    }
    restore_parked(branch)?;
    let manifest = serde_json::to_string(&job.manifest).map_err(StoreError::from)?;
    Ok((Some(manifest), widened))
}

/// Puts a parked branch back in the state it left (its park record's `prev_state`) and clears the
/// record. A record without a `prev_state` names no state to go back to, which the engine refuses.
pub(super) fn restore_parked(branch: &mut Branch) -> Result<(), DecisionError> {
    let prev_state = branch
        .park
        .as_ref()
        .and_then(|record| record.get("prev_state"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    apply_transition(branch, &prev_state)?;
    branch.park = None;
    Ok(())
}

/// Every decision, open or answered, oldest first.
pub async fn list(pool: &SqlitePool) -> Result<Vec<Decision>, DecisionError> {
    let rows: Vec<Decision> = sqlx::query_as(select_decisions!("ORDER BY at, id"))
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// The decision `id`, or `None` when there is none.
/// The stored Waiting payload JSON of decision `id`: `None` when the row is missing or carries
/// none (a free-text producer).
pub async fn payload(pool: &SqlitePool, id: &str) -> Result<Option<String>, DecisionError> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT payload FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(stored.flatten())
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<Decision>, DecisionError> {
    let row: Option<Decision> = sqlx::query_as(select_decisions!("WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// The decisions still waiting for an answer, oldest first.
pub async fn open(pool: &SqlitePool) -> Result<Vec<Decision>, DecisionError> {
    let rows: Vec<Decision> = sqlx::query_as(select_decisions!("WHERE status = ? ORDER BY at, id"))
        .bind(STATUS_OPEN)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Every decision of tree `tree_id`, open or answered, oldest first: what `GET /trees/{id}` reads
/// to show a parked branch's question and the decisions still waiting.
pub async fn for_tree(pool: &SqlitePool, tree_id: &str) -> Result<Vec<Decision>, DecisionError> {
    let rows: Vec<Decision> =
        sqlx::query_as(select_decisions!("WHERE tree_id = ? ORDER BY at, id"))
            .bind(tree_id)
            .fetch_all(pool)
            .await?;
    Ok(rows)
}

/// How many days an obsolete decision is kept before housekeeping deletes it.
pub const OBSOLETE_KEEP_DAYS: i64 = 7;

/// Deletes the obsolete decisions older than [`OBSOLETE_KEEP_DAYS`]; called by `run_housekeeping`.
/// Open and answered rows are never touched.
pub async fn prune_obsolete(
    pool: &SqlitePool,
    now: chrono::DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let cutoff = (now - chrono::Duration::days(OBSOLETE_KEEP_DAYS))
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    let done = sqlx::query("DELETE FROM decisions WHERE status = ? AND at < ?")
        .bind(STATUS_OBSOLETE)
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

pub use super::decisions_page::{page, page_by_class};

#[cfg(test)]
mod tests {
    use chrono::{DateTime, FixedOffset};
    use sqlx::SqlitePool;

    use super::*;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::store::{self, TreeJob};

    const CREATED: &str = "2026-10-30T10:00:00+00:00";
    /// Long before any clock reading a test can take, so a rewritten `at` cannot pass unnoticed.
    const OLD: &str = "2020-01-01T00:00:00+00:00";
    const T1: &str = "2026-10-30T11:00:00+00:00";
    const T2: &str = "2026-10-30T12:00:00+00:00";
    const T3: &str = "2026-10-30T13:00:00+00:00";

    const TREE: &str = "job-1";
    const ROOT: &str = "job-1-root";
    const BRANCH: &str = "api";
    const NODE: &str = "node-api";
    const OTHER_BRANCH: &str = "ui";
    const OTHER_NODE: &str = "node-ui";
    const QUESTION: &str = "pick A or B";
    const ANSWER: &str = "Pick A";
    const CHANNEL: &str = "telegram";

    // ----- fixtures -----

    async fn seed_node(
        pool: &SqlitePool,
        id: &str,
        kind: &str,
        parent_id: Option<&str>,
        depth: i64,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, 'Root', 'goal', 'running', ?, ?, ?)",
        )
        .bind(id)
        .bind(ROOT)
        .bind(parent_id)
        .bind(depth)
        .bind(kind)
        .bind(TREE)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Stores the job `TREE` with one branch per `(name, state, node id)`, and the node rows behind
    /// the job and its branches under the same ids.
    async fn seed_tree(pool: &SqlitePool, branches: &[(&str, &str, &str)]) {
        seed_node(pool, ROOT, "root", None, 0).await;
        let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        for &(name, state, node_id) in branches {
            if node_id != ROOT {
                seed_node(pool, node_id, "orchestrator", Some(ROOT), 1).await;
            }
            let mut branch = Branch::new(name, &[format!("core/src/{name}.rs")], "core", None);
            branch.state = state.to_owned();
            branch.node_id = Some(node_id.to_owned());
            manifest.branches.insert(name.to_owned(), branch);
        }
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: ROOT.to_owned(),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: CREATED.to_owned(),
            updated_at: CREATED.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
    }

    /// The job `TREE` with one branch `BRANCH` in `state`, behind the node `NODE`.
    async fn seed_one_branch(pool: &SqlitePool, state: &str) {
        seed_tree(pool, &[(BRANCH, state, NODE)]).await;
    }

    /// The job `TREE` with the branches `BRANCH` and `OTHER_BRANCH`, in these states.
    async fn seed_two_branches(pool: &SqlitePool, state: &str, other: &str) {
        let branches = [(BRANCH, state, NODE), (OTHER_BRANCH, other, OTHER_NODE)];
        seed_tree(pool, &branches).await;
    }

    async fn job(pool: &SqlitePool) -> TreeJob {
        store::load(pool, TREE).await.unwrap().unwrap()
    }

    async fn branch_of(pool: &SqlitePool, name: &str) -> Branch {
        job(pool).await.manifest.branches[name].clone()
    }

    /// The row as the database holds it, read past the module's own `list` and `open`.
    async fn stored(pool: &SqlitePool, id: &str) -> Decision {
        sqlx::query_as(select_decisions!("WHERE id = ?"))
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn decision_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn feed_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Every tree line in the feed, oldest first: `(kind, summary)`.
    async fn tree_lines(pool: &SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as("SELECT kind, summary FROM feed WHERE kind LIKE 'work_tree_%' ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn row(
        id: &str,
        at: &str,
        status: &str,
        answer_text: Option<&str>,
        origin: Option<&str>,
    ) -> Decision {
        Decision {
            id: id.to_owned(),
            tree_id: Some(TREE.to_owned()),
            node_id: Some(NODE.to_owned()),
            question: format!("question of {id}"),
            answer: answer_text.map(str::to_owned),
            origin: origin.map(str::to_owned),
            at: at.to_owned(),
            status: status.to_owned(),
            triage_class: None,
            proposed_answer: None,
            created_at: Some(at.to_owned()),
            answered_at: None,
        }
    }

    async fn seed_decision(pool: &SqlitePool, decision: &Decision) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&decision.id)
        .bind(&decision.tree_id)
        .bind(&decision.node_id)
        .bind(&decision.question)
        .bind(&decision.answer)
        .bind(&decision.origin)
        .bind(&decision.at)
        .bind(&decision.status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn backdate(pool: &SqlitePool, id: &str) {
        sqlx::query("UPDATE decisions SET at = ? WHERE id = ?")
            .bind(OLD)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The columns of an index, in index order.
    async fn index_columns(pool: &SqlitePool, index: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT name FROM pragma_index_info(?) ORDER BY seqno")
            .bind(index)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    fn instant(at: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(at).unwrap()
    }

    /// Open and answered rows, deliberately not inserted in the order they read back. `b-answered`
    /// and `d-open` share a time, so `id` decides between them.
    fn mixed_rows() -> Vec<Decision> {
        vec![
            row("c-open", T3, STATUS_OPEN, None, Some(ORIGIN_AGENT)),
            row(
                "a-answered",
                T1,
                STATUS_ANSWERED,
                Some("yes"),
                Some(CHANNEL),
            ),
            row("d-open", T2, STATUS_OPEN, None, Some(ORIGIN_AGENT)),
            row("b-answered", T2, STATUS_ANSWERED, Some("no"), Some("shell")),
        ]
    }

    fn ids(decisions: &[Decision]) -> Vec<&str> {
        decisions
            .iter()
            .map(|decision| decision.id.as_str())
            .collect()
    }

    // ----- the migration -----

    #[tokio::test]
    async fn migration_gives_decisions_the_exact_shape() {
        let pool = crate::testdb::fresh_pool().await;

        let columns: Vec<(String, String, i64, i64)> = sqlx::query_as(
            "SELECT name, type, \"notnull\", pk FROM pragma_table_info('decisions') ORDER BY cid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        // `id` reads as nullable: SQLite only implies NOT NULL on an INTEGER PRIMARY KEY.
        let expected: Vec<(String, String, i64, i64)> = [
            ("id", 0, 1),
            ("tree_id", 0, 0),
            ("node_id", 0, 0),
            ("question", 1, 0),
            ("answer", 0, 0),
            ("origin", 0, 0),
            ("at", 1, 0),
            ("status", 1, 0),
            // The default answer of `auto_default`.
            ("default_action", 0, 0),
            ("default_due", 0, 0),
            ("default_evidence", 0, 0),
            // When it was answered, and why it went obsolete.
            ("answered_at", 0, 0),
            ("obsolete_reason", 0, 0),
            // Triage (D1a): how, by whom and when it was closed, and what it duplicates.
            ("closed_reason", 0, 0),
            ("closed_by", 0, 0),
            ("closed_at", 0, 0),
            ("duplicate_of", 0, 0),
            ("citation", 0, 0),
            ("proposed_answer", 0, 0),
            ("triage_run_id", 0, 0),
            ("reopened_at", 0, 0),
            ("reopened_by", 0, 0),
            ("cause", 0, 0),
            // The structured Waiting payload (JSON), NULL for a free-text producer.
            ("payload", 0, 0),
            // The class a decision triage run gave it (noise, technical, owner, unclassified).
            ("triage_class", 0, 0),
            // When it was opened; an answer leaves it alone.
            ("created_at", 0, 0),
        ]
        .into_iter()
        .map(|(name, not_null, pk)| (name.to_owned(), "TEXT".to_owned(), not_null, pk))
        .collect();
        assert_eq!(columns, expected);

        assert_eq!(
            index_columns(&pool, "decisions_status").await,
            ["status", "at"]
        );
        assert_eq!(index_columns(&pool, "decisions_tree").await, ["tree_id"]);
    }

    // ----- park -----

    #[tokio::test]
    async fn park_writes_an_open_decision_with_origin_agent() {
        let pool = crate::testdb::fresh_pool().await;
        seed_two_branches(&pool, "building", "red").await;

        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        assert_eq!(STATUS_OPEN, "open");
        assert_eq!(ORIGIN_AGENT, "agent");
        assert!(!parked.id.is_empty());
        assert_eq!(parked.tree_id.as_deref(), Some(TREE));
        assert_eq!(parked.node_id.as_deref(), Some(NODE));
        assert_eq!(parked.question, QUESTION);
        assert_eq!(parked.answer, None);
        assert_eq!(parked.origin.as_deref(), Some(ORIGIN_AGENT));
        assert_eq!(parked.status, STATUS_OPEN);
        instant(&parked.at);
        assert_eq!(stored(&pool, &parked.id).await, parked);

        let other = park(&pool, TREE, OTHER_NODE, "pick C or D").await.unwrap();
        assert_ne!(other.id, parked.id);
        assert_eq!(decision_rows(&pool).await, 2);
    }

    #[tokio::test]
    async fn get_returns_the_row_by_id_or_none() {
        let pool = crate::testdb::fresh_pool().await;
        seed_two_branches(&pool, "building", "red").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        park(&pool, TREE, OTHER_NODE, "pick C or D").await.unwrap();

        assert_eq!(get(&pool, &parked.id).await.unwrap(), Some(parked));
        assert_eq!(get(&pool, "no-such-id").await.unwrap(), None);
    }

    // ----- answer_dropping -----

    #[tokio::test]
    async fn answer_dropping_drops_the_parked_branch_and_closes_every_park_of_its_node() {
        let pool = crate::testdb::fresh_pool().await;
        seed_two_branches(&pool, "building", "fixing").await;
        let earlier = park(&pool, TREE, NODE, "first question").await.unwrap();
        // A second park of the same node left the first open (the park record names the latest).
        let parked = sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES ('d-latest', ?, ?, 'second question', NULL, 'agent', ?, 'open')",
        )
        .bind(TREE)
        .bind(NODE)
        .bind(T1)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(parked.rows_affected(), 1);
        let mut job = job(&pool).await;
        job.manifest.branches.get_mut(BRANCH).unwrap().park =
            Some(serde_json::json!({"prev_state": "building", "decision_id": "d-latest"}));
        store::update(&pool, &job).await.unwrap();

        let answered = answer_dropping(&pool, "d-latest", "drop it", ORIGIN_CONDUCTOR)
            .await
            .unwrap();

        assert_eq!(answered.status, STATUS_ANSWERED);
        assert_eq!(answered.answer.as_deref(), Some("drop it"));
        assert_eq!(branch_of(&pool, BRANCH).await.state, "dropped");
        assert_eq!(branch_of(&pool, OTHER_BRANCH).await.state, "fixing");
        assert_eq!(stored(&pool, "d-latest").await.status, STATUS_ANSWERED);
        assert_eq!(stored(&pool, &earlier.id).await.status, STATUS_OBSOLETE);
    }

    #[tokio::test]
    async fn dropping_the_last_live_branch_finishes_the_job_held() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        answer_dropping(&pool, &parked.id, "drop it", ORIGIN_CONDUCTOR)
            .await
            .unwrap();

        let job = job(&pool).await;
        assert_eq!(job.state, "finished");
        assert_eq!(job.manifest.state, "finished");
        assert_eq!(job.manifest.extra["landing"], serde_json::json!("held"));
        let answered_at = stored(&pool, &parked.id).await.at;
        assert_eq!(
            job.manifest.extra["ended_at"],
            serde_json::json!(answered_at)
        );
    }

    #[tokio::test]
    async fn dropping_one_of_two_live_branches_leaves_the_job_open() {
        let pool = crate::testdb::fresh_pool().await;
        seed_two_branches(&pool, "building", "fixing").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        answer_dropping(&pool, &parked.id, "drop it", ORIGIN_CONDUCTOR)
            .await
            .unwrap();

        let job = job(&pool).await;
        assert_ne!(job.state, "finished");
        assert!(!job.manifest.extra.contains_key("landing"));
    }

    #[tokio::test]
    async fn answer_dropping_refuses_a_decision_no_branch_is_parked_on() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        // The branch left the park by other means: its decision cannot drop anything.
        let mut job = job(&pool).await;
        let branch = job.manifest.branches.get_mut(BRANCH).unwrap();
        branch.state = "building".to_owned();
        branch.park = None;
        store::update(&pool, &job).await.unwrap();

        let refused = answer_dropping(&pool, &parked.id, "drop", ORIGIN_CONDUCTOR).await;

        assert!(
            matches!(refused, Err(DecisionError::Invalid(_))),
            "{refused:?}"
        );
        assert_eq!(stored(&pool, &parked.id).await.status, STATUS_OPEN);
        assert_eq!(branch_of(&pool, BRANCH).await.state, "building");
        let again = answer_dropping(&pool, "d-nope", "drop", ORIGIN_CONDUCTOR).await;
        assert!(
            matches!(again, Err(DecisionError::NotFound(_))),
            "{again:?}"
        );
    }

    /// Gives the seeded tree a project, so the distillation hooks can scope what they queue.
    async fn give_the_tree_a_project(pool: &SqlitePool) {
        sqlx::query("UPDATE tree_jobs SET project_id = 'alpha' WHERE id = ?")
            .bind(TREE)
            .execute(pool)
            .await
            .unwrap();
    }

    /// `(cause, tree_id, node_id, request_id, decision_id)` of a `distill_queue` row.
    type QueuedRow = (
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    );

    /// The distillation queue.
    async fn queued(pool: &SqlitePool) -> Vec<QueuedRow> {
        sqlx::query_as(
            "SELECT cause, tree_id, node_id, request_id, decision_id FROM distill_queue ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn answering_a_tree_decision_queues_tree_parked_with_its_decision_id() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        give_the_tree_a_project(&pool).await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        assert!(
            queued(&pool).await.is_empty(),
            "parking alone queues nothing"
        );

        answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        assert_eq!(
            queued(&pool).await,
            vec![(
                "tree_parked".to_owned(),
                Some(TREE.to_owned()),
                Some(NODE.to_owned()),
                None,
                Some(parked.id.clone()),
            )]
        );
    }

    #[tokio::test]
    async fn answer_dropping_a_branch_queues_tree_parked() {
        let pool = crate::testdb::fresh_pool().await;
        // A second live branch keeps the job open, so no end-of-tree entry is queued as well.
        seed_two_branches(&pool, "building", "fixing").await;
        give_the_tree_a_project(&pool).await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        answer_dropping(&pool, &parked.id, "drop it", ORIGIN_CONDUCTOR)
            .await
            .unwrap();

        assert_eq!(branch_of(&pool, BRANCH).await.state, "dropped");
        assert_eq!(
            queued(&pool).await,
            vec![(
                "tree_parked".to_owned(),
                Some(TREE.to_owned()),
                Some(NODE.to_owned()),
                None,
                Some(parked.id.clone()),
            )]
        );
    }

    #[tokio::test]
    async fn park_moves_the_branch_to_parked_and_records_prev_state() {
        // Two states, so that a `prev_state` written as a constant cannot pass.
        for state in ["building", "red"] {
            let pool = crate::testdb::fresh_pool().await;
            seed_two_branches(&pool, state, "fixing").await;

            let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

            let branch = branch_of(&pool, BRANCH).await;
            assert_eq!(branch.state, "parked");
            let record = branch.park.expect("the branch holds its park record");
            assert!(record.is_object(), "{record}");
            assert_eq!(record["prev_state"].as_str(), Some(state));
            assert_eq!(record["decision_id"].as_str(), Some(parked.id.as_str()));

            let other = branch_of(&pool, OTHER_BRANCH).await;
            assert_eq!(other.state, "fixing");
            assert_eq!(other.park, None);
        }
    }

    #[tokio::test]
    async fn park_appends_a_work_tree_parked_feed_line_with_the_question() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        park(&pool, TREE, NODE, QUESTION).await.unwrap();

        let lines = tree_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, "work_tree_parked");
        assert!(
            lines[0].1.contains(&format!("precisa de: {QUESTION}")),
            "{}",
            lines[0].1
        );
    }

    #[tokio::test]
    async fn park_of_an_unknown_tree_or_node_is_no_branch_and_writes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let before = job(&pool).await;

        // The last pair names a real node of the tree that no branch stands behind.
        for (tree_id, node_id) in [("no-such-tree", NODE), (TREE, "no-such-node"), (TREE, ROOT)] {
            let error = park(&pool, tree_id, node_id, QUESTION).await.unwrap_err();

            assert!(matches!(error, DecisionError::NoBranch(_)), "{error:?}");
            assert_eq!(decision_rows(&pool).await, 0);
            assert_eq!(feed_rows(&pool).await, 0);
            assert_eq!(job(&pool).await, before);
        }
    }

    #[tokio::test]
    async fn park_of_a_branch_the_engine_refuses_writes_nothing() {
        for state in ["merged", "dropped", "parked"] {
            let pool = crate::testdb::fresh_pool().await;
            seed_one_branch(&pool, state).await;
            let before = job(&pool).await;

            let error = park(&pool, TREE, NODE, QUESTION).await.unwrap_err();

            assert!(
                matches!(error, DecisionError::Engine(_)),
                "{state}: {error:?}"
            );
            assert_eq!(decision_rows(&pool).await, 0, "{state}");
            assert_eq!(feed_rows(&pool).await, 0, "{state}");
            assert_eq!(job(&pool).await, before, "{state}");
        }
    }

    #[tokio::test]
    async fn park_or_ask_on_an_already_parked_branch_answers_none() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "building", ROOT)]).await;

        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("the first question parks the root branch");
        let second = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        assert_eq!(second, None);
        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(
            feed_rows(&pool).await,
            1,
            "the second call adds no feed line"
        );
        let record = branch_of(&pool, "root")
            .await
            .park
            .expect("the root branch keeps its park record");
        assert_eq!(record["decision_id"].as_str(), Some(first.id.as_str()));
    }

    #[tokio::test]
    async fn park_or_ask_on_a_dropped_branch_answers_none() {
        for state in ["dropped", "merged", "done"] {
            let pool = crate::testdb::fresh_pool().await;
            seed_one_branch(&pool, state).await;
            let before = job(&pool).await;

            let answer = park_or_ask(&pool, TREE, NODE, QUESTION).await.unwrap();

            assert_eq!(answer, None, "{state}");
            assert_eq!(decision_rows(&pool).await, 0, "{state}");
            assert_eq!(feed_rows(&pool).await, 0, "{state}");
            assert_eq!(job(&pool).await, before, "{state}");
        }
    }

    #[tokio::test]
    async fn park_or_ask_on_a_dropped_root_branch_asks_the_owner_on_the_root() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;

        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("a dropped root is still asked");
        let second = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        assert_eq!(second, None);
        assert_eq!(decision_rows(&pool).await, 1);
        let loaded = job(&pool).await;
        assert_eq!(
            loaded.manifest.extra[ROOT_PARK_KEY]["decision_id"].as_str(),
            Some(first.id.as_str())
        );
        assert_eq!(branch_of(&pool, "root").await.state, "dropped");
    }

    /// An obsolete root decision with the same question must not be minted
    /// again on the next tick.
    #[tokio::test]
    async fn ask_root_does_not_remint_an_obsolete_identical_question() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;
        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("a dropped root is asked once");
        assert!(
            mark_obsolete(&pool, &first.id, "the root no longer waits")
                .await
                .unwrap()
        );

        let again = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        assert_eq!(again, None);
        assert_eq!(decision_rows(&pool).await, 1);
    }

    /// A decision a triage rule closed is suppressed like an obsolete one, or the next tick would
    /// mint it anew and the rule would close it again, forever.
    #[tokio::test]
    async fn ask_root_does_not_remint_a_closed_identical_question() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;
        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("a dropped root is asked once");
        sqlx::query("UPDATE decisions SET status = 'closed' WHERE id = ?")
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();

        let again = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        assert_eq!(again, None);
        assert_eq!(decision_rows(&pool).await, 1);
    }

    /// Past the re-mint window the decision is asked again, but the same cause is not put on the
    /// feed a second time within the hour.
    #[tokio::test]
    async fn ask_root_puts_one_feed_line_per_cause_per_hour() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;
        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("asked once");
        let earlier = (Utc::now() - chrono::Duration::minutes(11))
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        sqlx::query("UPDATE decisions SET status = 'closed', at = ? WHERE id = ?")
            .bind(earlier)
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();

        let again = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        assert!(again.is_some(), "the window has passed");
        assert_eq!(decision_rows(&pool).await, 2);
        let lines: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_parked'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lines, 1, "one line for the one cause");
    }

    /// The obsolete guard is a window, not a ban: past 10 minutes the same question is asked again.
    #[tokio::test]
    async fn ask_root_asks_again_once_the_obsolete_window_has_passed() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;
        let first = park_or_ask(&pool, TREE, ROOT, QUESTION)
            .await
            .unwrap()
            .expect("a dropped root is asked once");
        assert!(
            mark_obsolete(&pool, &first.id, "the root no longer waits")
                .await
                .unwrap()
        );
        let eleven_minutes_ago = (Utc::now() - chrono::Duration::minutes(11))
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        sqlx::query("UPDATE decisions SET at = ? WHERE id = ?")
            .bind(eleven_minutes_ago)
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();

        let again = park_or_ask(&pool, TREE, ROOT, QUESTION).await.unwrap();

        let again = again.expect("an obsolete decision older than the window no longer suppresses");
        assert_ne!(again.id, first.id);
        assert_eq!(decision_rows(&pool).await, 2);
    }

    #[tokio::test]
    async fn park_or_ask_on_a_parked_ordinary_branch_answers_none() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        let first = park_or_ask(&pool, TREE, NODE, QUESTION)
            .await
            .unwrap()
            .expect("the first question parks the branch");
        let second = park_or_ask(&pool, TREE, NODE, QUESTION).await.unwrap();

        assert_eq!(second, None);
        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(
            feed_rows(&pool).await,
            1,
            "the second call adds no feed line"
        );
        let record = branch_of(&pool, BRANCH)
            .await
            .park
            .expect("the branch keeps its park record");
        assert_eq!(record["decision_id"].as_str(), Some(first.id.as_str()));
    }

    /// `park_or_ask` is idempotent, but `park` remains strict.
    #[tokio::test]
    async fn park_still_refuses_a_double_park() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        park(&pool, TREE, NODE, QUESTION).await.unwrap();
        let error = park(&pool, TREE, NODE, QUESTION).await.unwrap_err();

        assert!(matches!(error, DecisionError::Engine(_)), "{error:?}");
    }

    // ----- answer -----

    #[tokio::test]
    async fn answer_records_text_origin_and_time() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        // Whole-second clocks can read the same twice, which would hide an `at` left as it was.
        backdate(&pool, &parked.id).await;

        let answered = answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        assert_eq!(STATUS_ANSWERED, "answered");
        assert_eq!(answered.id, parked.id);
        assert_eq!(answered.question, QUESTION);
        assert_eq!(answered.answer.as_deref(), Some(ANSWER));
        assert_eq!(answered.origin.as_deref(), Some(CHANNEL));
        assert_eq!(answered.status, STATUS_ANSWERED);
        assert!(
            instant(&answered.at) >= instant(&parked.at),
            "{}",
            answered.at
        );
        assert!(instant(&answered.at) > instant(OLD), "{}", answered.at);
        assert_eq!(stored(&pool, &parked.id).await, answered);
    }

    #[tokio::test]
    async fn answer_sets_answered_at_as_rfc3339() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        let before: Option<String> =
            sqlx::query_scalar("SELECT answered_at FROM decisions WHERE id = ?")
                .bind(&parked.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(before, None);

        let answered = answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        let stored_at: Option<String> =
            sqlx::query_scalar("SELECT answered_at FROM decisions WHERE id = ?")
                .bind(&parked.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let stored_at = stored_at.expect("answered_at must be set");
        assert!(chrono::DateTime::parse_from_rfc3339(&stored_at).is_ok());
        assert_eq!(stored_at, answered.at);
    }

    #[tokio::test]
    async fn answer_by_auto_default_origin_sets_answered_at() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        answer(&pool, &parked.id, ANSWER, "auto_default")
            .await
            .unwrap();

        let stored_at: Option<String> =
            sqlx::query_scalar("SELECT answered_at FROM decisions WHERE id = ?")
                .bind(&parked.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&stored_at.unwrap()).is_ok());
    }

    #[tokio::test]
    async fn answer_keeps_created_at_and_records_who_answered() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        assert_eq!(parked.created_at.as_deref(), Some(parked.at.as_str()));
        assert_eq!(parked.answered_at, None);
        // Pretend the question was opened long ago.
        sqlx::query("UPDATE decisions SET created_at = ?, at = ? WHERE id = ?")
            .bind(OLD)
            .bind(OLD)
            .bind(&parked.id)
            .execute(&pool)
            .await
            .unwrap();

        let answered = answer(&pool, &parked.id, ANSWER, ORIGIN_CONDUCTOR)
            .await
            .unwrap();

        assert_eq!(answered.created_at.as_deref(), Some(OLD));
        let answered_at = answered.answered_at.as_deref().expect("answered_at set");
        assert!(instant(answered_at) > instant(OLD), "{answered_at}");
        assert_eq!(answered.origin.as_deref(), Some(ORIGIN_CONDUCTOR));
        assert_eq!(stored(&pool, &parked.id).await, answered);
    }

    #[tokio::test]
    async fn insert_without_created_at_gets_it_from_at() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO decisions (id, question, origin, at, status) VALUES ('d-x', 'q', 'agent', ?, 'open')",
        )
        .bind(T1)
        .execute(&pool)
        .await
        .unwrap();
        let row = get(&pool, "d-x").await.unwrap().unwrap();
        assert_eq!(row.created_at.as_deref(), Some(T1));
        assert_eq!(row.answered_at, None);
    }

    #[tokio::test]
    async fn mark_obsolete_closes_only_open_rows_and_is_idempotent() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        assert!(mark_obsolete(&pool, &parked.id, "tree gone").await.unwrap());
        assert!(!mark_obsolete(&pool, &parked.id, "other").await.unwrap());
        assert!(!mark_obsolete(&pool, "no-such-id", "x").await.unwrap());

        let (status, reason, answer): (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT status, obsolete_reason, answer FROM decisions WHERE id = ?")
                .bind(&parked.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, STATUS_OBSOLETE);
        assert_eq!(status, "obsolete");
        assert_eq!(reason.as_deref(), Some("tree gone"));
        assert_eq!(answer, None);
    }

    #[tokio::test]
    async fn mark_obsolete_never_touches_an_answered_row() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        assert!(!mark_obsolete(&pool, &parked.id, "late").await.unwrap());

        let (status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, obsolete_reason FROM decisions WHERE id = ?")
                .bind(&parked.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, STATUS_ANSWERED);
        assert_eq!(reason, None);
    }

    #[tokio::test]
    async fn park_then_answer_leaves_the_question_and_the_answer_in_the_tree_journal() {
        use crate::tree_journal::{Kind, list_tree};
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        let entries = list_tree(&pool, TREE).await.unwrap();
        let asked = entries
            .iter()
            .find(|entry| entry.kind == Kind::DecisionAsked)
            .expect("the park is journaled");
        assert!(asked.text.contains(QUESTION), "{:?}", asked.text);
        let answered = entries
            .iter()
            .find(|entry| entry.kind == Kind::DecisionAnswered)
            .expect("the answer is journaled");
        assert!(answered.text.contains(ANSWER), "{:?}", answered.text);
        assert!(asked.seq < answered.seq);
    }

    #[tokio::test]
    async fn park_then_unpark_keeps_the_reason_in_the_journal() {
        use crate::tree_journal::{Kind, list_tree};
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

        // The branch is back at work, yet the journal still says why it was parked.
        assert_eq!(branch_of(&pool, BRANCH).await.state, "building");
        let entries = list_tree(&pool, TREE).await.unwrap();
        let park_entry = entries
            .iter()
            .find(|entry| entry.kind == Kind::Park)
            .expect("the park is journaled");
        assert!(park_entry.text.contains(QUESTION), "{:?}", park_entry.text);
        let reason = park_entry
            .payload
            .as_ref()
            .and_then(|payload| payload.get("reason"))
            .and_then(Value::as_str)
            .expect("the park keeps its reason");
        assert!(reason.contains(QUESTION), "{reason:?}");
        let unpark_entry = entries
            .iter()
            .find(|entry| entry.kind == Kind::Unpark)
            .expect("the unpark is journaled");
        assert!(park_entry.seq < unpark_entry.seq);
    }

    #[tokio::test]
    async fn answer_resumes_the_branch_to_its_prev_state_and_clears_the_park() {
        for state in ["building", "red"] {
            let pool = crate::testdb::fresh_pool().await;
            seed_one_branch(&pool, state).await;
            let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
            assert_eq!(branch_of(&pool, BRANCH).await.state, "parked");

            answer(&pool, &parked.id, ANSWER, CHANNEL).await.unwrap();

            let branch = branch_of(&pool, BRANCH).await;
            assert_eq!(branch.state, state);
            assert_eq!(branch.park, None);
        }
    }

    #[tokio::test]
    async fn answer_of_an_unknown_id_is_not_found() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        let before = job(&pool).await;

        let error = answer(&pool, "no-such-decision", ANSWER, CHANNEL)
            .await
            .unwrap_err();

        assert!(matches!(error, DecisionError::NotFound(_)), "{error:?}");
        assert_eq!(stored(&pool, &parked.id).await, parked);
        assert_eq!(job(&pool).await, before);
    }

    #[tokio::test]
    async fn a_second_answer_is_refused_and_keeps_the_first() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let first = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        answer(&pool, &first.id, ANSWER, CHANNEL).await.unwrap();
        // Backdated so that a refused answer rewriting `at` cannot land on the same clock reading.
        backdate(&pool, &first.id).await;
        let kept = stored(&pool, &first.id).await;
        assert_eq!(kept.answer.as_deref(), Some(ANSWER));

        let error = answer(&pool, &first.id, "Pick B", "shell")
            .await
            .unwrap_err();

        assert!(
            matches!(error, DecisionError::AlreadyDecided(_)),
            "{error:?}"
        );
        assert_eq!(stored(&pool, &first.id).await, kept);
        assert_eq!(branch_of(&pool, BRANCH).await.state, "building");

        // Parked again on a new question: the spent decision must not resume the branch.
        let second = park(&pool, TREE, NODE, "pick C or D").await.unwrap();
        let before = job(&pool).await;

        let error = answer(&pool, &first.id, "Pick B", "shell")
            .await
            .unwrap_err();

        assert!(
            matches!(error, DecisionError::AlreadyDecided(_)),
            "{error:?}"
        );
        assert_eq!(stored(&pool, &first.id).await, kept);
        assert_eq!(stored(&pool, &second.id).await, second);
        assert_eq!(job(&pool).await, before);
        assert_eq!(branch_of(&pool, BRANCH).await.state, "parked");
    }

    #[tokio::test]
    async fn answer_without_a_tree_only_updates_the_row() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let before = job(&pool).await;
        let treeless = Decision {
            tree_id: None,
            node_id: None,
            ..row("treeless", OLD, STATUS_OPEN, None, None)
        };
        seed_decision(&pool, &treeless).await;

        let answered = answer(&pool, &treeless.id, ANSWER, CHANNEL).await.unwrap();

        assert_eq!(answered.tree_id, None);
        assert_eq!(answered.node_id, None);
        assert_eq!(answered.question, treeless.question);
        assert_eq!(answered.answer.as_deref(), Some(ANSWER));
        assert_eq!(answered.origin.as_deref(), Some(CHANNEL));
        assert_eq!(answered.status, STATUS_ANSWERED);
        assert!(instant(&answered.at) > instant(OLD), "{}", answered.at);
        assert_eq!(stored(&pool, &treeless.id).await, answered);
        assert_eq!(job(&pool).await, before);
    }

    // ----- list and open -----

    #[tokio::test]
    async fn list_is_one_list_ordered_by_time_with_origin() {
        let pool = crate::testdb::fresh_pool().await;
        let rows = mixed_rows();
        for decision in &rows {
            seed_decision(&pool, decision).await;
        }

        let listed = list(&pool).await.unwrap();

        assert_eq!(
            ids(&listed),
            ["a-answered", "b-answered", "d-open", "c-open"]
        );
        // Whole rows, so that `origin` and the rest are read back and not only ordered.
        let expected = [
            rows[1].clone(),
            rows[3].clone(),
            rows[2].clone(),
            rows[0].clone(),
        ];
        assert_eq!(listed, expected);
    }

    #[tokio::test]
    async fn for_tree_lists_only_the_rows_of_that_tree_oldest_first() {
        let pool = crate::testdb::fresh_pool().await;
        for decision in &mixed_rows() {
            seed_decision(&pool, decision).await;
        }
        let mut elsewhere = row("e-elsewhere", T1, STATUS_OPEN, None, Some(ORIGIN_AGENT));
        elsewhere.tree_id = Some("another-tree".to_owned());
        seed_decision(&pool, &elsewhere).await;
        let mut ownerless = row("f-ownerless", T1, STATUS_OPEN, None, Some(ORIGIN_AGENT));
        ownerless.tree_id = None;
        seed_decision(&pool, &ownerless).await;

        let listed = for_tree(&pool, TREE).await.unwrap();

        assert_eq!(
            ids(&listed),
            ["a-answered", "b-answered", "d-open", "c-open"]
        );
        assert_eq!(
            ids(&for_tree(&pool, "another-tree").await.unwrap()),
            ["e-elsewhere"]
        );
        assert!(for_tree(&pool, "no-such-tree").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_lists_only_undecided_rows() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(open(&pool).await.unwrap(), Vec::<Decision>::new());
        let rows = mixed_rows();
        for decision in &rows {
            seed_decision(&pool, decision).await;
        }

        let undecided = open(&pool).await.unwrap();

        assert_eq!(ids(&undecided), ["d-open", "c-open"]);
        assert_eq!(undecided, [rows[2].clone(), rows[0].clone()]);
    }

    #[tokio::test]
    async fn an_ownerless_decision_is_listed_among_the_open_ones_and_asked_twice_writes_once() {
        let pool = crate::testdb::fresh_pool().await;

        let first = ask_ownerless(&pool, "d-ticket-7", QUESTION).await.unwrap();
        let second = ask_ownerless(&pool, "d-ticket-7", "a different wording")
            .await
            .unwrap();

        assert_eq!(
            (first.tree_id.as_deref(), first.node_id.as_deref()),
            (None, None)
        );
        assert_eq!(first.status, STATUS_OPEN);
        assert_eq!(second, first, "the second ask returns the stored decision");
        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(
            feed_rows(&pool).await,
            1,
            "the second ask adds no feed line"
        );
        let lines = tree_lines(&pool).await;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, FEED_KIND);
        assert!(lines[0].1.contains("d-ticket-7") && lines[0].1.contains(QUESTION));
        assert_eq!(open(&pool).await.unwrap(), [first]);
    }

    // ----- a fence park: the owner's answer can widen the branch's paths -----

    const REFUSAL: &str = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [core/src/api.rs]: core/src/hooks/pretool.rs, core/src/hooks/other.rs. Move that change to the branch that owns those paths, or have the parent widen this branch's paths.";

    /// A green branch the path fence refused: its refusal is recorded and its node is parked.
    async fn fence_parked(pool: &SqlitePool) -> Decision {
        seed_one_branch(pool, "green").await;
        let mut held = job(pool).await;
        held.manifest
            .branches
            .get_mut(BRANCH)
            .unwrap()
            .extra
            .insert("fence_refusal".to_owned(), json!(REFUSAL));
        store::update(pool, &held).await.unwrap();
        park(pool, TREE, NODE, REFUSAL).await.unwrap()
    }

    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[tokio::test]
    async fn a_structured_widen_adds_exactly_the_paths_the_owner_sent() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        let (_, widened) = answer_widening(
            &pool,
            &parked.id,
            "yes, it is the same change",
            CHANNEL,
            Some(&paths(&["core/src/hooks/pretool.rs"])),
        )
        .await
        .unwrap();

        assert_eq!(widened, Some(paths(&["core/src/hooks/pretool.rs"])));
        let branch = branch_of(&pool, BRANCH).await;
        assert_eq!(
            branch.paths,
            paths(&["core/src/api.rs", "core/src/hooks/pretool.rs"]),
            "the second named file was not asked for"
        );
        assert_eq!(branch.state, "green");
        assert_eq!(branch.park, None);
        assert!(!branch.extra.contains_key("fence_refusal"));
        assert!(!branch.extra.contains_key("fence_decision_id"));
        assert_eq!(stored(&pool, &parked.id).await.status, STATUS_ANSWERED);
    }

    #[tokio::test]
    async fn a_widen_text_widens_by_the_files_the_refusal_names() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        let (_, widened) = answer_widening(&pool, &parked.id, "Widen paths", CHANNEL, None)
            .await
            .unwrap();

        let named = paths(&["core/src/hooks/pretool.rs", "core/src/hooks/other.rs"]);
        assert_eq!(widened, Some(named.clone()));
        let branch = branch_of(&pool, BRANCH).await;
        assert_eq!(branch.paths[0], "core/src/api.rs");
        assert_eq!(branch.paths[1..], named[..]);
        assert_eq!(branch.state, "green");
        assert!(!branch.extra.contains_key("fence_refusal"));
    }

    #[tokio::test]
    async fn a_widen_records_who_widened_what_and_why() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        answer_widening(&pool, &parked.id, "widen", CHANNEL, None)
            .await
            .unwrap();

        let record = &branch_of(&pool, BRANCH).await.extra["widened"][0];
        assert_eq!(record["by"], json!(CHANNEL));
        assert_eq!(record["decision"], json!(parked.id));
        assert_eq!(record["answer"], json!("widen"));
        assert_eq!(
            record["paths"],
            json!(["core/src/hooks/pretool.rs", "core/src/hooks/other.rs"])
        );
    }

    #[tokio::test]
    async fn a_widen_needs_no_live_parent() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;
        sqlx::query("UPDATE work_nodes SET status = 'failed' WHERE id = ?")
            .bind(ROOT)
            .execute(&pool)
            .await
            .unwrap();

        answer_widening(&pool, &parked.id, "widen", CHANNEL, None)
            .await
            .unwrap();

        let branch = branch_of(&pool, BRANCH).await;
        assert_eq!(branch.state, "green");
        assert_eq!(branch.paths.len(), 3);
    }

    #[tokio::test]
    async fn a_widen_never_adds_a_path_nobody_named() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        let (_, widened) = answer_widening(
            &pool,
            &parked.id,
            "widen everything",
            CHANNEL,
            Some(&paths(&[
                "core/src/hooks/pretool.rs",
                "core/src/hooks/pretool.rs",
            ])),
        )
        .await
        .unwrap();

        assert_eq!(widened, Some(paths(&["core/src/hooks/pretool.rs"])));
        assert_eq!(
            branch_of(&pool, BRANCH).await.paths,
            paths(&["core/src/api.rs", "core/src/hooks/pretool.rs"]),
            "an explicit list beats the text and is not padded by the refusal's files"
        );
    }

    #[tokio::test]
    async fn widen_paths_on_a_park_that_is_not_a_fence_refusal_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;
        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();

        let error = answer_widening(
            &pool,
            &parked.id,
            ANSWER,
            CHANNEL,
            Some(&paths(&["core/src/x.rs"])),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, DecisionError::Invalid(_)), "{error:?}");
        assert_eq!(stored(&pool, &parked.id).await.status, STATUS_OPEN);
        assert_eq!(branch_of(&pool, BRANCH).await.state, "parked");
    }

    #[tokio::test]
    async fn an_empty_widen_path_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        let error = answer_widening(&pool, &parked.id, "widen", CHANNEL, Some(&paths(&["  "])))
            .await
            .unwrap_err();

        assert!(matches!(error, DecisionError::Invalid(_)), "{error:?}");
        assert_eq!(stored(&pool, &parked.id).await.status, STATUS_OPEN);
    }

    #[tokio::test]
    async fn another_answer_to_a_fence_park_widens_nothing_and_remembers_the_decision() {
        let pool = crate::testdb::fresh_pool().await;
        let parked = fence_parked(&pool).await;

        let (_, widened) = answer_widening(&pool, &parked.id, "split it up", CHANNEL, None)
            .await
            .unwrap();

        assert_eq!(widened, None);
        let branch = branch_of(&pool, BRANCH).await;
        assert_eq!(branch.paths, paths(&["core/src/api.rs"]));
        assert_eq!(branch.state, "green");
        assert_eq!(branch.extra["fence_decision_id"], json!(parked.id));
    }

    #[tokio::test]
    async fn a_repeated_refusal_reuses_the_decision_id() {
        let pool = crate::testdb::fresh_pool().await;
        let first = fence_parked(&pool).await;
        answer(&pool, &first.id, "split it up", CHANNEL)
            .await
            .unwrap();
        let again = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [core/src/api.rs]: core/src/hooks/third.rs. Move that change";

        let second = park(&pool, TREE, NODE, again).await.unwrap();

        assert_eq!(second.id, first.id);
        assert_eq!(decision_rows(&pool).await, 1);
        let row = stored(&pool, &first.id).await;
        assert_eq!(row.status, STATUS_OPEN);
        assert_eq!(row.answer, None);
        assert_eq!(row.question, again);
        let branch = branch_of(&pool, BRANCH).await;
        assert_eq!(branch.state, "parked");
        assert_eq!(branch.park.unwrap()["decision_id"], json!(first.id));
    }

    // ----- the structured payload (waiting-rework §S4.4, §S6.4) -----

    const PAYLOAD_A: &str = r#"{"type":"gate_red","summary":"3 of 412 tests failed"}"#;
    const PAYLOAD_B: &str = r#"{"type":"fence","summary":"outside its paths"}"#;

    #[tokio::test]
    async fn the_payload_migration_applies_to_a_database_that_already_holds_rows() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE decisions (id TEXT PRIMARY KEY, question TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO decisions (id, question) VALUES ('d-old', 'q')")
            .execute(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../../migrations/0425_decisions_payload.sql"))
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(payload(&pool, "d-old").await.unwrap(), None);
        sqlx::query("UPDATE decisions SET payload = ? WHERE id = 'd-old'")
            .bind(PAYLOAD_A)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            payload(&pool, "d-old").await.unwrap().as_deref(),
            Some(PAYLOAD_A)
        );
    }

    #[tokio::test]
    async fn the_free_text_writers_store_no_payload() {
        let pool = crate::testdb::fresh_pool().await;
        seed_two_branches(&pool, "building", "building").await;

        let parked = park(&pool, TREE, NODE, QUESTION).await.unwrap();
        let pending = ask_pending(&pool, TREE, OTHER_NODE, "pick C or D")
            .await
            .unwrap();
        let ownerless = ask_ownerless(&pool, "d-own", "cap").await.unwrap();

        for id in [&parked.id, &pending.id, &ownerless.id] {
            assert_eq!(payload(&pool, id).await.unwrap(), None, "{id}");
        }
        assert_eq!(payload(&pool, "d-missing").await.unwrap(), None);
    }

    #[tokio::test]
    async fn park_with_payload_stores_the_payload_verbatim() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        let parked = park_with_payload(&pool, TREE, NODE, QUESTION, PAYLOAD_A)
            .await
            .unwrap();

        assert_eq!(
            payload(&pool, &parked.id).await.unwrap().as_deref(),
            Some(PAYLOAD_A)
        );
        assert_eq!(stored(&pool, &parked.id).await, parked);
    }

    #[tokio::test]
    async fn park_reopening_a_decision_rewrites_its_payload() {
        let pool = crate::testdb::fresh_pool().await;
        let first = fence_parked(&pool).await;
        sqlx::query("UPDATE decisions SET payload = ? WHERE id = ?")
            .bind(PAYLOAD_A)
            .bind(&first.id)
            .execute(&pool)
            .await
            .unwrap();
        answer(&pool, &first.id, "split it up", CHANNEL)
            .await
            .unwrap();

        let second = park_with_payload(&pool, TREE, NODE, "again", PAYLOAD_B)
            .await
            .unwrap();

        assert_eq!(second.id, first.id);
        assert_eq!(
            payload(&pool, &first.id).await.unwrap().as_deref(),
            Some(PAYLOAD_B)
        );

        // A free-text reopen drops the stale payload instead of keeping it.
        answer(&pool, &first.id, "again", CHANNEL).await.unwrap();
        let third = park(&pool, TREE, NODE, "once more").await.unwrap();
        assert_eq!(third.id, first.id);
        assert_eq!(payload(&pool, &first.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn ask_pending_with_payload_stores_it_and_leaves_a_twin_alone() {
        let pool = crate::testdb::fresh_pool().await;
        seed_one_branch(&pool, "building").await;

        let asked = ask_pending_with_payload(&pool, TREE, NODE, QUESTION, "d-p1", PAYLOAD_A)
            .await
            .unwrap();
        let twin = ask_pending_with_payload(&pool, TREE, NODE, QUESTION, "d-p2", PAYLOAD_B)
            .await
            .unwrap();

        assert_eq!(asked.id, "d-p1");
        assert_eq!(twin.id, "d-p1");
        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(
            payload(&pool, "d-p1").await.unwrap().as_deref(),
            Some(PAYLOAD_A)
        );
    }

    #[tokio::test]
    async fn ask_ownerless_with_payload_stores_it_and_keeps_the_first_on_a_repeat() {
        let pool = crate::testdb::fresh_pool().await;

        ask_ownerless_with_payload(&pool, "d-own", "cap", PAYLOAD_A)
            .await
            .unwrap();
        ask_ownerless_with_payload(&pool, "d-own", "cap", PAYLOAD_B)
            .await
            .unwrap();

        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(
            payload(&pool, "d-own").await.unwrap().as_deref(),
            Some(PAYLOAD_A)
        );
    }

    #[tokio::test]
    async fn ask_root_with_payload_stores_it_on_the_root_decision() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;

        let asked = ask_root_with_payload(&pool, TREE, ROOT, QUESTION, PAYLOAD_A)
            .await
            .unwrap()
            .expect("a dropped root is asked");

        assert_eq!(
            payload(&pool, &asked.id).await.unwrap().as_deref(),
            Some(PAYLOAD_A)
        );
    }

    // ----- the owner-answer predicate -----

    /// A launch row under `key` for `NODE`, in the order of the calls.
    async fn seed_launch(pool: &SqlitePool, key: &str) {
        sqlx::query(
            "INSERT INTO tree_launches (node_id, key, prompt, project_id, cwd, mode, created_at)
             VALUES (?, ?, 'p', NULL, NULL, 'work', ?)",
        )
        .bind(NODE)
        .bind(key)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    #[test]
    fn only_a_hand_answer_is_an_owner_answer() {
        let answered = |origin: Option<&str>| row("d", T1, STATUS_ANSWERED, Some("x"), origin);
        for owner in ["owner", "shell", "telegram", "browser", ORIGIN_CONDUCTOR] {
            assert!(is_owner_answer(&answered(Some(owner))), "{owner}");
        }
        for auto in [
            ORIGIN_AGENT,
            "auto",
            "driver",
            "auto_default",
            "resolver",
            "judge",
            "",
            "  ",
        ] {
            assert!(!is_owner_answer(&answered(Some(auto))), "{auto:?}");
        }
        assert!(!is_owner_answer(&answered(None)));
        // Whatever the origin, a decision that is not answered is no answer.
        let open = row("d", T1, STATUS_OPEN, None, Some("owner"));
        assert!(!is_owner_answer(&open));
        let stale = row("d", T1, "obsolete", Some("x"), Some("owner"));
        assert!(!is_owner_answer(&stale));
    }

    #[tokio::test]
    async fn a_deleted_decision_is_not_an_owner_answer() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[(BRANCH, "running", NODE)]).await;
        seed_decision(
            &pool,
            &row("d-1", T1, STATUS_ANSWERED, Some("x"), Some("owner")),
        )
        .await;
        assert!(owner_answered(&pool, "d-1").await.unwrap());

        sqlx::query("DELETE FROM decisions WHERE id = 'd-1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!owner_answered(&pool, "d-1").await.unwrap());
    }

    #[tokio::test]
    async fn the_last_owner_answer_skips_auto_stale_and_deleted_launches() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[(BRANCH, "running", NODE)]).await;
        assert_eq!(last_owner_answer_seq(&pool, NODE).await.unwrap(), 0);

        for (id, status, origin) in [
            ("d-owner", STATUS_ANSWERED, "shell"),
            ("d-auto", STATUS_ANSWERED, "auto"),
            ("d-stale", "obsolete", "owner"),
        ] {
            seed_decision(&pool, &row(id, T1, status, Some("x"), Some(origin))).await;
        }
        seed_launch(&pool, "decision-d-owner").await;
        let owner_seq = last_owner_answer_seq(&pool, NODE).await.unwrap();
        assert!(owner_seq > 0);

        // Later launches of an automatic, a stale and a deleted decision do not move it.
        seed_launch(&pool, "decision-d-auto").await;
        seed_launch(&pool, "decision-d-stale").await;
        seed_launch(&pool, "decision-d-gone").await;
        assert_eq!(last_owner_answer_seq(&pool, NODE).await.unwrap(), owner_seq);
    }

    /// A raise of a cause the node already has
    /// open writes no second row, even when only a count in the wording moved.
    #[tokio::test]
    async fn ask_pending_twice_for_one_cause_leaves_one_row() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "running", ROOT)]).await;
        let first = ask_pending(&pool, TREE, ROOT, "landing failed after 5 attempt(s)")
            .await
            .unwrap();
        let again = ask_pending(&pool, TREE, ROOT, "landing failed after 6 attempt(s)")
            .await
            .unwrap();

        assert_eq!(again.id, first.id);
        assert_eq!(decision_rows(&pool).await, 1);
        assert_eq!(feed_rows(&pool).await, 1);
        let other = ask_pending(&pool, TREE, ROOT, "a different question")
            .await
            .unwrap();
        assert_ne!(other.id, first.id);
        assert_eq!(decision_rows(&pool).await, 2);
    }

    /// A recently obsoleted root question stays quiet when only its count changed.
    #[tokio::test]
    async fn ask_root_does_not_remint_an_obsolete_question_that_differs_by_a_count() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, &[("root", "dropped", ROOT)]).await;
        let first = park_or_ask(&pool, TREE, ROOT, "landing failed after 5 attempt(s)")
            .await
            .unwrap()
            .expect("asked once");
        assert!(mark_obsolete(&pool, &first.id, "moved on").await.unwrap());

        let again = park_or_ask(&pool, TREE, ROOT, "landing failed after 6 attempt(s)")
            .await
            .unwrap();

        assert_eq!(again, None);
        assert_eq!(decision_rows(&pool).await, 1);
    }
}
