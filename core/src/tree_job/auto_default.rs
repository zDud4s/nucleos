//! A default answer for a question to the owner, applied when nobody answers in time.
//!
//! - A question with a safe default carries it in three nullable columns of `decisions`: the
//!   action, its deadline and the evidence the feed line quotes.
//! - Only two actions are admitted, because only they throw no work away and merge no unverified
//!   code: [`DefaultAction::RelaunchFreshWithDiagnosis`] and
//!   [`DefaultAction::SplitRemainingIntoNewNodes`]. Dropping the branch or accepting a flaky test
//!   is not representable, so no caller can attach it.
//! - [`sweep`] (called from `wrap::tick`) answers an expired default as the owner would, with the
//!   origin [`ORIGIN`], through `open::answer_and_relaunch`. One default per node and three per job
//!   at most, counted from the answered rows; past the cap the question keeps waiting for the owner
//!   and its default is cleared.
//! - Product, budget and irreversible questions never get one: they call plain
//!   `decisions::park_or_ask`.
//!
//! After the defaults, [`sweep`] also drives the decision runs (see below). `split_remaining_into_new_nodes`
//! has no mechanism to call yet: the sweep leaves it for the owner.
//!
//! The `autonomy:` section of `speed.yaml` tunes it ([`Config`]); the kill switch is
//! `autonomy.auto_default: false`, read when the default would be applied.

use std::path::Path;

use chrono::{Duration, SecondsFormat, Utc};
use sqlx::SqlitePool;

use super::decisions::{self, Decision, DecisionError};
use super::store;
use crate::state::AppState;

/// The `origin` an applied default leaves on the answered row.
pub const ORIGIN: &str = "auto_default";

const FEED_KIND: &str = "work_tree_auto_default";

/// Two hours without an answer.
const DEFAULT_DEADLINE_SECS: i64 = 2 * 3600;
const DEFAULT_PER_NODE: i64 = 1;
const DEFAULT_PER_JOB: i64 = 3;

/// The only default actions there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultAction {
    /// Start the node again with fresh context and the diagnosis attached.
    RelaunchFreshWithDiagnosis,
    /// Split what is left of the node into new nodes.
    SplitRemainingIntoNewNodes,
}

impl DefaultAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RelaunchFreshWithDiagnosis => "relaunch_fresh_with_diagnosis",
            Self::SplitRemainingIntoNewNodes => "split_remaining_into_new_nodes",
        }
    }

    /// `None` for anything that is not an admitted default, e.g. `drop_branch` or `accept_flaky`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "relaunch_fresh_with_diagnosis" => Some(Self::RelaunchFreshWithDiagnosis),
            "split_remaining_into_new_nodes" => Some(Self::SplitRemainingIntoNewNodes),
            _ => None,
        }
    }

    /// Whether the sweep has a mechanism to apply it.
    fn applicable(self) -> bool {
        matches!(self, Self::RelaunchFreshWithDiagnosis)
    }

    /// What the feed line says was done.
    fn describe(self) -> &'static str {
        match self {
            Self::RelaunchFreshWithDiagnosis => {
                "relaunch the node with fresh context and the diagnosis attached"
            }
            Self::SplitRemainingIntoNewNodes => "split the rest of the node into new nodes",
        }
    }
}

/// The `autonomy:` knobs of the default answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub deadline_secs: i64,
    pub per_node: i64,
    pub per_job: i64,
    /// `autonomy.max_handoffs`: how many continuations one handoff chain may hold.
    pub max_handoffs: usize,
}

/// The default of `autonomy.max_handoffs`.
pub const DEFAULT_MAX_HANDOFFS: usize = 3;

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            deadline_secs: DEFAULT_DEADLINE_SECS,
            per_node: DEFAULT_PER_NODE,
            per_job: DEFAULT_PER_JOB,
            max_handoffs: DEFAULT_MAX_HANDOFFS,
        }
    }
}

impl Config {
    /// The `autonomy:` mapping of a `speed.yaml` over the defaults. A missing or mistyped key keeps
    /// its default; malformed text gives the defaults.
    pub fn from_yaml(text: &str) -> Self {
        let defaults = Self::default();
        let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
            return defaults;
        };
        let Some(section) = doc.get("autonomy") else {
            return defaults;
        };
        let number = |key: &str, default: i64| {
            section
                .get(key)
                .and_then(serde_yaml::Value::as_i64)
                .filter(|value| *value >= 0)
                .unwrap_or(default)
        };
        Self {
            enabled: section
                .get("auto_default")
                .and_then(serde_yaml::Value::as_bool)
                .unwrap_or(defaults.enabled),
            deadline_secs: number("auto_default_deadline_minutes", defaults.deadline_secs / 60)
                * 60,
            per_node: number("auto_default_per_node", defaults.per_node),
            per_job: number("auto_default_per_job", defaults.per_job),
            max_handoffs: section
                .get("max_handoffs")
                .and_then(serde_yaml::Value::as_i64)
                .filter(|value| *value > 0)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(defaults.max_handoffs),
        }
    }

    /// Best effort: `<root>/.nucleos/workflow/speed.yaml`, else the defaults.
    pub fn load(project_root: &str) -> Self {
        std::fs::read_to_string(Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
            .map_or_else(|_| Self::default(), |text| Self::from_yaml(&text))
    }
}

/// What the sweep does with an expired default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Apply,
    /// `autonomy.auto_default` is off.
    Disabled,
    /// An unknown action, or one with no mechanism yet.
    NotApplicable,
    /// The node already had its default.
    NodeCapped,
    /// The job already had its defaults.
    JobCapped,
}

pub fn verdict(config: &Config, action: &str, node_applied: i64, job_applied: i64) -> Verdict {
    if !config.enabled {
        return Verdict::Disabled;
    }
    if !DefaultAction::parse(action).is_some_and(DefaultAction::applicable) {
        return Verdict::NotApplicable;
    }
    if node_applied >= config.per_node {
        return Verdict::NodeCapped;
    }
    if job_applied >= config.per_job {
        return Verdict::JobCapped;
    }
    Verdict::Apply
}

fn stamp(at: chrono::DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Gives the open decision `decision_id` a default: `action` after the job's deadline. Refused,
/// writing nothing, for a decision that is answered, has one already, or belongs to no tree job.
/// An attached default is announced in the feed with its deadline at once (spec B2, AC7), so the
/// owner sees what will happen, and when, before it happens.
pub async fn attach(
    pool: &SqlitePool,
    decision_id: &str,
    action: DefaultAction,
    evidence: &str,
) -> Result<bool, DecisionError> {
    let row: Option<(Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT tree_id, node_id, question FROM decisions WHERE id = ?")
            .bind(decision_id)
            .fetch_optional(pool)
            .await?;
    let Some((Some(tree_id), node_id, question)) = row else {
        return Ok(false);
    };
    let Some(job) = store::load(pool, &tree_id).await? else {
        return Ok(false);
    };
    let config = Config::load(&job.manifest.project_root);
    // `auto_default: false`: no default is stored and none is announced, so the feed never
    // promises an action the sweep would refuse to take.
    if !config.enabled {
        return Ok(false);
    }
    let due = stamp(Utc::now() + Duration::seconds(config.deadline_secs));
    let updated = sqlx::query(
        "UPDATE decisions SET default_action = ?, default_due = ?, default_evidence = ?
         WHERE id = ? AND status = ? AND default_action IS NULL",
    )
    .bind(action.as_str())
    .bind(&due)
    .bind(evidence)
    .bind(decision_id)
    .bind(decisions::STATUS_OPEN)
    .execute(pool)
    .await?;
    if updated.rows_affected() == 0 {
        return Ok(false);
    }
    let line = declared_line(
        &job.goal,
        node_id.as_deref(),
        decision_id,
        &question,
        action,
        &due,
        evidence,
    );
    crate::feed::append(
        pool,
        job.project_id.as_deref(),
        FEED_KIND,
        &line,
        None,
        None,
    )
    .await?;
    Ok(true)
}

/// The feed line that announces a default when its question is asked.
fn declared_line(
    goal: &str,
    node_id: Option<&str>,
    decision_id: &str,
    question: &str,
    action: DefaultAction,
    due: &str,
    evidence: &str,
) -> String {
    format!(
        "{goal}: default declared — node {}, decision {decision_id} — question: {question} — if \
         nobody answers by {due}: {} — evidence: {evidence}",
        node_id.unwrap_or("-"),
        action.describe()
    )
}

/// [`decisions::park_or_ask`] for a question whose default is `action`, backed by `evidence`.
pub async fn park_or_ask_with_default(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    question: &str,
    action: DefaultAction,
    evidence: &str,
) -> Result<Option<Decision>, DecisionError> {
    let asked = decisions::park_or_ask(pool, tree_id, node_id, question).await?;
    if let Some(decision) = &asked {
        attach(pool, &decision.id, action, evidence).await?;
    }
    Ok(asked)
}

type Expired = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

/// One pass over the open decisions whose default is due. A failure on one is logged and stops no
/// other. Safe to call again at any time: an applied default is an answered row.
pub async fn sweep(state: &AppState) {
    let pool = &state.pool;
    let due: Result<Vec<Expired>, _> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, default_action, default_evidence FROM decisions
         WHERE status = ? AND default_action IS NOT NULL AND default_due <= ?
         AND (tree_id IS NULL OR tree_id NOT IN \
              (SELECT j.id FROM tree_jobs j JOIN project_pauses p ON p.project_id = j.project_id))
         ORDER BY default_due, id",
    )
    .bind(decisions::STATUS_OPEN)
    .bind(stamp(Utc::now()))
    .fetch_all(pool)
    .await;
    let due = match due {
        Ok(due) => due,
        Err(error) => {
            tracing::warn!(%error, "could not list the due defaults");
            return;
        }
    };
    for row in due {
        let id = row.0.clone();
        if let Err(error) = apply_one(state, row).await {
            tracing::warn!(decision = %id, %error, "could not apply a default answer");
        }
    }
    super::standing_answers::sweep(state).await;
    decision_run_tick(state).await;
}

async fn applied_count(
    pool: &SqlitePool,
    column: &'static str,
    value: &str,
) -> Result<i64, sqlx::Error> {
    // `AssertSqlSafe`: `column` is one of two literal column names, and the value is bound.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM decisions WHERE origin = ? AND {column} = ?"
    )))
    .bind(ORIGIN)
    .bind(value)
    .fetch_one(pool)
    .await
}

async fn apply_one(state: &AppState, row: Expired) -> Result<(), String> {
    let pool = &state.pool;
    let (id, tree_id, node_id, question, action_text, evidence) = row;
    let (Some(tree_id), Some(node_id)) = (tree_id, node_id) else {
        return Ok(());
    };
    let Some(job) = store::load(pool, &tree_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let config = Config::load(&job.manifest.project_root);
    let node_applied = applied_count(pool, "node_id", &node_id)
        .await
        .map_err(|e| e.to_string())?;
    let job_applied = applied_count(pool, "tree_id", &tree_id)
        .await
        .map_err(|e| e.to_string())?;
    match verdict(&config, &action_text, node_applied, job_applied) {
        Verdict::Apply => {}
        Verdict::Disabled | Verdict::NotApplicable => return Ok(()),
        Verdict::NodeCapped | Verdict::JobCapped => {
            // The ceiling is spent: the question waits for the owner and says no default is coming.
            sqlx::query(
                "UPDATE decisions SET default_action = NULL, default_due = NULL,
                        default_evidence = NULL WHERE id = ? AND status = ?",
            )
            .bind(&id)
            .bind(decisions::STATUS_OPEN)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            return Ok(());
        }
    }
    let action = DefaultAction::parse(&action_text).ok_or("unknown action")?;
    let evidence = evidence.unwrap_or_default();
    let text = format!(
        "No answer came in time, so the default applies: {}. Question: {question} Evidence: \
         {evidence} Diagnose the cause first, then go on.",
        action.describe()
    );
    match super::open::answer_and_relaunch(state, &id, &text, ORIGIN).await {
        Ok(_) => {}
        // The owner answered first.
        Err(DecisionError::AlreadyDecided(_)) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    let line = format!(
        "{}: default applied — node {node_id}, decision {id} — question: {question} — evidence: \
         {evidence} — action: {}",
        job.goal,
        action.describe()
    );
    crate::feed::append(
        pool,
        job.project_id.as_deref(),
        FEED_KIND,
        &line,
        None,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ----- decision runs -----
//
// For every question that is not owner-only the tree launches ONE read-only run of its own
// orchestrator, and that run's text is applied as the answer at once through
// `auto_resolve::resolve_decision` (the normal `decisions::answer` path, then
// `relaunch::answer_and_relaunch`). A run still live after `decision_run_context::DEADLINE_SECS`
// is marked `owner` and the question stays open for the conductor or owner. The flag and the caps are
// `auto_resolve`'s (`autonomy.tree_decides_itself`, `decision_runs_per_node`,
// `decision_runs_per_job`); runs in flight count against them, and when they are spent the question
// falls through to the owner. A run is recorded in `tree_transitions` as
// `(node, "decision_run", decision id)` with the run id as result, so a decision gets one run,
// ever; `failed` (or an empty reservation) leaves the question to the owner for good.

const DECISION_RUN: &str = "decision_run";
pub(super) const RUN_FAILED: &str = "failed";
/// An answer is appended to a prompt: keep it a directive, not an essay.
const MAX_ANSWER_CHARS: usize = 4000;
/// The standing mandate every decision run carries.
const MANDATE: &str = "develop this spec until it is done";

/// The kind of a question (`decisions` has no kind column): the tag its call site gave it, else
/// the wording of its HEADER (never the appended handoff). Anything not recognised as owner-only is
/// `ordinary`. See `decision_kind`.
pub(super) fn classify(question: &str) -> &'static str {
    super::decision_kind::kind_of(question)
}

/// The reply that sends a decision to the owner (see `decision_kind::wants_owner`).
pub(super) const RUN_OWNER: &str = "owner";

/// The prompt of a decision run. `spec_path` is the spec or plan the tree is finishing, when its
/// goal names one.
pub(super) fn decision_prompt(
    goal: &str,
    node_id: &str,
    branch_state: &str,
    question: &str,
    spec_path: Option<&str>,
    context: &str,
) -> String {
    let spec = super::autonomy_rules::spec_line(spec_path);
    let question = super::decision_kind::strip_tag(question);
    let preamble = super::node_run::HEADLESS_PREAMBLE;
    format!(
        "{preamble}\n\nYou are the orchestrator of a NucleOS tree, deciding for the owner. \
         Standing mandate: {MANDATE}.\n\nTree goal: {goal}\n{spec}\nNode: {node_id}\nBranch state: {branch_state}\n\n\
         {context}Question the tree is stuck on:\n{question}\n\n\
         Answer from the spec and repo state. Do not edit anything. Reply with the answer only: a \
         short, concrete instruction for the node, no preamble. Only reply OWNER (the single word, \
         then one line saying why) if the answer would change the spec's scope, needs an \
         irreversible outward action, or edits a governance file (nucleos.tests.yaml, \
         scripts/gates.sh, core/Cargo.toml, a bundle skill). A prerequisite that lives on a sibling \
         branch that has not landed is not the owner's: tell the node to wait for that branch, not \
         to reimplement it. Tests red outside the node's diff are pre-existing: tell it to \
         continue."
    )
}

/// The answer text of a finished run, bounded; `None` when it said nothing usable.
pub(super) fn answer_of(status: &str, stdout: Option<&str>) -> Option<String> {
    if status != "completed" {
        return None;
    }
    let stdout = stdout?;
    // The run's stdout is the whole stream-json transcript: the answer is its final `result`.
    let extracted = crate::execution::runner::extract_reply(stdout);
    if extracted.is_none() && looks_like_stream_json(stdout) {
        // A transcript with no result text: never record raw events as the answer.
        return None;
    }
    let text = extracted.as_deref().unwrap_or(stdout).trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(MAX_ANSWER_CHARS).collect())
}

/// Whether `text` begins with a stream-json event line (a JSON object carrying a `type`).
fn looks_like_stream_json(text: &str) -> bool {
    let Some(first) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return false;
    };
    first.starts_with('{')
        && serde_json::from_str::<serde_json::Value>(first).is_ok_and(|v| v.get("type").is_some())
}

/// One pass over the open tree decisions. A failure on one is logged and stops no other.
pub(super) async fn decision_run_tick(state: &AppState) {
    let rows: Result<Vec<(String, String, String, String)>, _> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question FROM decisions
         WHERE status = ? AND tree_id IS NOT NULL AND node_id IS NOT NULL ORDER BY at, id",
    )
    .bind(decisions::STATUS_OPEN)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not list the open decisions for decision runs");
            return;
        }
    };
    for (id, tree_id, node_id, question) in rows {
        if let Err(error) = decision_run_step(state, &id, &tree_id, &node_id, &question).await {
            tracing::warn!(decision = %id, %error, "decision run step failed");
        }
    }
}

pub(super) async fn run_recorded(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node_id)
    .bind(DECISION_RUN)
    .bind(decision_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Option::unwrap_or_default))
}

async fn set_run_result(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
    result: &str,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE tree_transitions SET result = ? WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(result)
    .bind(node_id)
    .bind(DECISION_RUN)
    .bind(decision_id)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Self-answers so far for a node or a job: answered with origin `auto`/`driver`, plus every
/// decision that ever got a decision-run row, whatever its result or status. A run that failed or
/// whose decision went obsolete still cost plan, so it stays in the budget.
pub(super) async fn runs_spent(
    pool: &SqlitePool,
    column: &'static str,
    value: &str,
) -> Result<i64, sqlx::Error> {
    // `AssertSqlSafe`: `column` is one of two literal column names, and the value is bound.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM decisions d WHERE d.{column} = ? AND (
            d.origin IN ('auto', 'driver')
            OR EXISTS (
                SELECT 1 FROM tree_transitions t
                WHERE t.node_id = d.node_id AND t.transition = '{DECISION_RUN}'
                  AND t.key = d.id))"
    )))
    .bind(value)
    .fetch_one(pool)
    .await
}

async fn decision_run_step(
    state: &AppState,
    id: &str,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<(), String> {
    let recorded = run_recorded(&state.pool, node_id, id)
        .await
        .map_err(|e| e.to_string())?;
    match recorded.as_deref() {
        // Failed, or reserved and never stored: the owner keeps it.
        Some("") | Some(RUN_FAILED) | Some(RUN_OWNER) => Ok(()),
        Some(run_id) => collect_decision_run(state, id, node_id, run_id).await,
        None => launch_decision_run(state, id, tree_id, node_id, question).await,
    }
}

async fn launch_decision_run(
    state: &AppState,
    id: &str,
    tree_id: &str,
    node_id: &str,
    question: &str,
) -> Result<(), String> {
    use super::auto_resolve as resolve;
    let pool = &state.pool;
    // Sweep order: a decision the obsolete sweep is about to close gets no claim and no run.
    if super::obsolete::is_obsolete(pool, id)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let Some(job) = store::load(pool, tree_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let config = resolve::Config::load(&job.manifest.project_root);
    let node_spent = runs_spent(pool, "node_id", node_id)
        .await
        .map_err(|e| e.to_string())?;
    let job_spent = runs_spent(pool, "tree_id", tree_id)
        .await
        .map_err(|e| e.to_string())?;
    if resolve::verdict(&config, classify(question), node_spent, job_spent)
        != resolve::Verdict::Resolve
    {
        return Ok(());
    }
    let claimed = sqlx::query(
        "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
         VALUES (?, ?, ?, '', ?) ON CONFLICT (node_id, transition, key) DO NOTHING",
    )
    .bind(node_id)
    .bind(DECISION_RUN)
    .bind(id)
    .bind(stamp(Utc::now()))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if claimed == 0 {
        return Ok(());
    }
    let branch_state = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
        .map_or_else(
            || "no branch".to_owned(),
            |branch| format!("{} is {}", branch.name, branch.state),
        );
    let spec_path = super::autonomy_rules::spec_path_from_goal(&job.goal);
    let context = decision_context(pool, &job, id, node_id, question).await;
    let text = decision_prompt(
        &job.goal,
        node_id,
        &branch_state,
        question,
        spec_path.as_deref(),
        &context,
    );
    // "shadow" is plan-only: no worktree, no edits.
    let started = crate::execution::runs::create_run_inner(
        state,
        text,
        job.project_id.clone(),
        None,
        "shadow",
        false,
    )
    .await;
    match started {
        Ok(run_id) => set_run_result(pool, node_id, id, &run_id.to_string()).await,
        // The account's plan limit holds claude runs: nothing started, so the claim is given back.
        // Leaving the row would be counted by `runs_spent` and burn the decision's budget on a run
        // that never existed; the next tick asks again.
        Err(
            held @ (crate::execution::runs::CreateRunError::AccountLimit(_)
            | crate::execution::runs::CreateRunError::Paused),
        ) => {
            sqlx::query(
                "DELETE FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
            )
            .bind(node_id)
            .bind(DECISION_RUN)
            .bind(id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
            tracing::info!(
                node_id,
                decision = id,
                reason = %held,
                "decision run held back by the account limit or a project pause; trying again later"
            );
            Ok(())
        }
        Err(error) => {
            set_run_result(pool, node_id, id, RUN_FAILED).await?;
            Err(format!("could not start the decision run: {error:?}"))
        }
    }
}

/// The context block of the prompt. Every part fails open: a part that cannot be read is left out.
async fn decision_context(
    pool: &SqlitePool,
    job: &store::TreeJob,
    id: &str,
    node_id: &str,
    question: &str,
) -> String {
    use super::decision_run_context as ctx;
    let family = ctx::family_section(pool, &job.manifest, node_id)
        .await
        .unwrap_or_default();
    let log = ctx::master_log(&job.manifest.project_root).await;
    let precedent = ctx::find_precedent(pool, &job.id, id, question)
        .await
        .unwrap_or(None);
    ctx::render(&family, &log, precedent.as_ref())
}

async fn collect_decision_run(
    state: &AppState,
    id: &str,
    node_id: &str,
    run_id: &str,
) -> Result<(), String> {
    use super::auto_resolve as resolve;
    let pool = &state.pool;
    if super::relaunch::run_is_live(pool, run_id)
        .await
        .map_err(|e| e.to_string())?
    {
        // Still running: past the deadline the decision is left to the conductor or owner.
        let claimed = super::decision_run_context::claimed_at(pool, node_id, id)
            .await
            .map_err(|e| e.to_string())?;
        if claimed.is_some_and(|at| super::decision_run_context::past_deadline(&at, Utc::now())) {
            tracing::warn!(
                decision = id,
                node_id,
                run_id,
                "decision run missed its deadline; the decision stays open for the conductor or owner"
            );
            return set_run_result(pool, node_id, id, RUN_OWNER).await;
        }
        return Ok(());
    }
    let Ok(number) = run_id.parse::<i64>() else {
        return set_run_result(pool, node_id, id, RUN_FAILED).await;
    };
    let run = crate::execution::runs::run_output::get_with_status(pool, number)
        .await
        .map_err(|e| e.to_string())?;
    let Some(answer) = run.and_then(|(status, out)| answer_of(&status, out.stdout.as_deref()))
    else {
        return set_run_result(pool, node_id, id, RUN_FAILED).await;
    };
    // The run said the answer is the owner's (scope change, irreversible outward action, governance
    // file), or it would edit a governance file the question was about: the owner keeps it.
    let question = decisions::get(pool, id)
        .await
        .map_err(|e| e.to_string())?
        .map(|decision| decision.question)
        .unwrap_or_default();
    if super::decision_kind::wants_owner(&answer)
        || super::decision_kind::governance_in_play(&question, &answer)
    {
        return set_run_result(pool, node_id, id, RUN_OWNER).await;
    }
    // `resolve_decision` re-checks the flag and the caps against answered rows.
    match resolve::resolve_decision(state, id, "ordinary", &answer, resolve::Origin::Auto).await {
        Ok(resolve::Outcome::Resolved(_) | resolve::Outcome::AlreadyDecided) => Ok(()),
        Ok(resolve::Outcome::Declined(_) | resolve::Outcome::NotATreeDecision) => {
            set_run_result(pool, node_id, id, RUN_FAILED).await
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod decision_run_tests {
    //! Tests of the decision runs.

    use super::*;
    use crate::tree_job::auto_resolve;
    use crate::tree_job::model::Manifest;
    use crate::tree_job::store::TreeJob;

    #[test]
    fn owner_only_questions_are_recognised_from_their_wording() {
        let budget = "Node n1 was not started again: the tree budget does not permit it (x). \
                      Raise the budget, or say how the node should go on.";
        let ticket =
            "Ticket #5 k was launched twice and nobody fixed it. Pick an owner or close it.";
        assert_eq!(classify(budget), "budget_raise");
        assert_eq!(classify(ticket), "ticket_ownership");
        assert_eq!(classify("May I edit scripts/gates.sh?"), "governance_file");
        assert_eq!(classify("Edit nucleos.tests.yaml?"), "governance_file");
        assert_eq!(
            classify("Widen the declared paths to core/?"),
            "widen_paths"
        );
        for kind in [
            "governance_file",
            "widen_paths",
            "budget_raise",
            "ticket_ownership",
        ] {
            assert!(auto_resolve::is_owner_only(kind), "{kind}");
        }
    }

    #[test]
    fn everything_else_is_ordinary_including_a_stalled_tree() {
        assert_eq!(classify("which way?"), "ordinary");
        assert_eq!(
            classify("The tree has not moved for 30 minutes: nothing runs. What should it do?"),
            "ordinary"
        );
        assert!(!auto_resolve::is_owner_only("ordinary"));
    }

    #[test]
    fn the_prompt_carries_mandate_question_and_state() {
        let text = decision_prompt("Ship B", "n7", "b1 is parked", "which way?", None, "");
        for part in [MANDATE, "Ship B", "n7", "b1 is parked", "which way?"] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.contains("Spec: none"), "{text}");
    }

    #[test]
    fn the_prompt_opens_with_the_headless_preamble_once() {
        use crate::tree_job::node_run::HEADLESS_PREAMBLE;
        let text = decision_prompt("Ship B", "n7", "b1 is parked", "which way?", None, "");
        assert!(text.starts_with(HEADLESS_PREAMBLE), "{text}");
        assert_eq!(text.matches(HEADLESS_PREAMBLE).count(), 1, "{text}");
    }

    #[test]
    fn the_prompt_carries_the_spec_path_and_the_owner_escape() {
        let goal = "Finish the spec at C:/state/specs/2026-x.md (Title). Make every one true.";
        let spec = crate::tree_job::autonomy_rules::spec_path_from_goal(goal);
        let text = decision_prompt(
            goal,
            "n7",
            "b1 is parked",
            "which way?",
            spec.as_deref(),
            "",
        );
        assert!(text.contains("Spec: C:/state/specs/2026-x.md"), "{text}");
        assert!(
            text.contains("Answer from the spec and repo state"),
            "{text}"
        );
        for part in [
            "OWNER",
            "change the spec's scope",
            "irreversible outward action",
            "governance file",
        ] {
            assert!(text.contains(part), "{part}");
        }
    }

    #[test]
    fn a_handoff_that_mentions_a_budget_is_not_owner_only() {
        let question = "node n1 of branch api reported blocked; how should it go on?\n\n\
                        The node's own report:\nBlocked reason: out of budget, widen the path";
        assert_eq!(classify(question), "ordinary");
        assert_eq!(
            auto_resolve::verdict(&auto_resolve::Config::default(), classify(question), 0, 0),
            auto_resolve::Verdict::Resolve
        );
    }

    #[test]
    fn only_a_completed_run_with_text_answers() {
        assert_eq!(
            answer_of("completed", Some("  go left \n")).as_deref(),
            Some("go left")
        );
        assert_eq!(answer_of("completed", Some("  ")), None);
        assert_eq!(answer_of("completed", None), None);
        assert_eq!(answer_of("failed", Some("go left")), None);
        let long = "x".repeat(MAX_ANSWER_CHARS + 50);
        assert_eq!(
            answer_of("completed", Some(&long)).unwrap().chars().count(),
            MAX_ANSWER_CHARS
        );
    }

    const HOOK_LINE: &str =
        r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart"}"#;

    #[test]
    fn a_stream_json_run_answers_with_its_result_text() {
        let stream = format!(
            "{HOOK_LINE}\n{}\n{}\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"thinking"}]}}"#,
            r#"{"type":"result","subtype":"success","result":"go left"}"#
        );
        assert_eq!(
            answer_of("completed", Some(&stream)).as_deref(),
            Some("go left")
        );
    }

    #[test]
    fn unparsed_stream_json_is_never_recorded_as_an_answer() {
        let stream = format!("{HOOK_LINE}\n{}\n", r#"{"type":"system","subtype":"init"}"#);
        assert_eq!(answer_of("completed", Some(&stream)), None);
    }

    #[test]
    fn a_stream_json_run_answers_with_its_last_result_trimmed() {
        let stream = format!(
            "{HOOK_LINE}\n{}\n{}\n",
            r#"{"type":"result","subtype":"success","result":"first"}"#,
            r#"{"type":"result","subtype":"success","result":"  go right \n"}"#
        );
        assert_eq!(
            answer_of("completed", Some(&stream)).as_deref(),
            Some("go right")
        );
    }

    #[test]
    fn a_stream_json_run_with_an_empty_result_is_not_an_answer() {
        let stream = format!(
            "{HOOK_LINE}\n{}\n",
            r#"{"type":"result","subtype":"success","result":"  "}"#
        );
        assert_eq!(answer_of("completed", Some(&stream)), None);
    }

    // ----- database -----

    const TREE: &str = "dr-job";
    const NODE: &str = "dr-node";
    const AT: &str = "2020-01-01T00:00:00+00:00";

    async fn state() -> AppState {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(std::time::Duration::from_secs(60)),
            std::time::Duration::from_secs(600),
        )
        .await;
        state
    }

    async fn seed_job(pool: &SqlitePool) {
        let manifest = Manifest::new(TREE, "feat/dr", "Decide it", "C:/nowhere", &[]);
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: "dr-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/dr".to_owned()),
            goal: "Decide it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: AT.to_owned(),
            updated_at: AT.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
        // A live node: without this row `obsolete::verdict` judges every decision on `NODE`
        // obsolete ("node no longer exists") and the launch returns before any cap logic.
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, 'dr-root', 1, 'orchestrator', 'title', 'goal', 'running', NULL, ?, ?, ?)",
        )
        .bind(NODE)
        .bind(TREE)
        .bind(AT)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_open(pool: &SqlitePool, id: &str, question: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, ?, ?, ?, NULL, 'agent', ?, 'open')",
        )
        .bind(id)
        .bind(TREE)
        .bind(NODE)
        .bind(question)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_transition(pool: &SqlitePool, id: &str, result: &str) {
        seed_transition_at(pool, id, result, AT).await;
    }

    async fn seed_transition_at(pool: &SqlitePool, id: &str, result: &str, at: &str) {
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
             VALUES (?, 'decision_run', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(id)
        .bind(result)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &SqlitePool, status: &str, stdout: Option<&str>) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, stdout, mode, created_at)
             VALUES ('p', ?, ?, 'shadow', ?)",
        )
        .bind(status)
        .bind(stdout)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn row(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, answer, origin FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_finished_decision_run_is_applied_as_the_answer_at_once() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", "which way?").await;
        let run = seed_run(&state.pool, "completed", Some("take the left branch")).await;
        seed_transition(&state.pool, "d-1", &run.to_string()).await;

        decision_run_tick(&state).await;

        let (status, answer, origin) = row(&state.pool, "d-1").await;
        assert_eq!(status, "answered");
        assert_eq!(answer.as_deref(), Some("take the left branch"));
        assert_eq!(origin.as_deref(), Some("auto"));
    }

    #[tokio::test]
    async fn a_failed_decision_run_leaves_the_question_with_the_owner_for_good() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", "which way?").await;
        let run = seed_run(&state.pool, "failed", Some("boom")).await;
        seed_transition(&state.pool, "d-1", &run.to_string()).await;

        decision_run_tick(&state).await;
        decision_run_tick(&state).await;

        assert_eq!(row(&state.pool, "d-1").await.0, "open");
        let result = run_recorded(&state.pool, NODE, "d-1").await.unwrap();
        assert_eq!(result.as_deref(), Some(RUN_FAILED));
    }

    #[tokio::test]
    async fn an_owner_only_question_gets_no_run() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(
            &state.pool,
            "d-1",
            "Raise the budget, or say how the node should go on.",
        )
        .await;

        decision_run_tick(&state).await;

        assert_eq!(run_recorded(&state.pool, NODE, "d-1").await.unwrap(), None);
        assert_eq!(row(&state.pool, "d-1").await.0, "open");
    }

    #[tokio::test]
    async fn spent_caps_start_no_run_and_runs_in_flight_count() {
        let state = state().await;
        seed_job(&state.pool).await;
        // Three runs in flight on the node: the per-node default cap is spent.
        for n in 0..3 {
            let id = format!("d-{n}");
            seed_open(&state.pool, &id, "which way?").await;
            let run = seed_run(&state.pool, "running", None).await;
            seed_transition(&state.pool, &id, &run.to_string()).await;
        }
        assert_eq!(runs_spent(&state.pool, "node_id", NODE).await.unwrap(), 3);
        seed_open(&state.pool, "d-9", "which way?").await;

        decision_run_tick(&state).await;

        assert_eq!(run_recorded(&state.pool, NODE, "d-9").await.unwrap(), None);
        assert_eq!(row(&state.pool, "d-9").await.0, "open");
    }

    /// Closes `id` the way the sweep does, leaving its run row behind.
    async fn make_obsolete(pool: &SqlitePool, id: &str) {
        assert!(
            decisions::mark_obsolete(pool, id, "the root no longer waits")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn runs_spent_counts_obsolete_and_failed_decision_runs() {
        let state = state().await;
        seed_job(&state.pool).await;
        // An obsolete decision whose run was launched, and an open one whose run failed: both
        // cost a plan run, so both count against the caps.
        seed_open(&state.pool, "d-obs", "which way?").await;
        let run = seed_run(&state.pool, "completed", Some("left")).await;
        seed_transition(&state.pool, "d-obs", &run.to_string()).await;
        make_obsolete(&state.pool, "d-obs").await;
        seed_open(&state.pool, "d-fail", "which way?").await;
        seed_transition(&state.pool, "d-fail", RUN_FAILED).await;

        assert_eq!(runs_spent(&state.pool, "node_id", NODE).await.unwrap(), 2);
        assert_eq!(runs_spent(&state.pool, "tree_id", TREE).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn decision_run_tick_stops_at_the_cap_over_many_obsolete_decisions() {
        let state = state().await;
        seed_job(&state.pool).await;
        // Three obsolete decisions with a run each: the per-node default cap (3) is spent.
        for n in 0..3 {
            let id = format!("d-{n}");
            seed_open(&state.pool, &id, "which way?").await;
            let run = seed_run(&state.pool, "failed", Some("429")).await;
            seed_transition(&state.pool, &id, &run.to_string()).await;
            make_obsolete(&state.pool, &id).await;
        }
        seed_open(&state.pool, "d-9", "which way?").await;

        decision_run_tick(&state).await;

        assert_eq!(run_recorded(&state.pool, NODE, "d-9").await.unwrap(), None);
        assert_eq!(row(&state.pool, "d-9").await.0, "open");
    }

    /// The root's branch is dropped, landing sits at the cap and asks on the root every tick, the
    /// sweep runs, and the decision runs follow.
    #[tokio::test]
    async fn landing_at_cap_on_merged_root_stays_bounded_over_many_ticks() {
        const PER_NODE_CAP: i64 = 3;
        let state = state().await;
        let pool = &state.pool;
        seed_job(pool).await;
        let mut job = store::load(pool, TREE).await.unwrap().unwrap();
        let mut branch = crate::tree_job::model::Branch::new("root", &[], "core", None);
        branch.state = "dropped".to_owned();
        branch.node_id = Some(job.root_node_id.clone());
        job.manifest.branches.insert("root".to_owned(), branch);
        store::update(pool, &job).await.unwrap();
        let root = job.root_node_id.clone();

        for _ in 0..50 {
            decisions::park_or_ask(pool, TREE, &root, "Landing is at its cap. What now?")
                .await
                .unwrap();
            decision_run_tick(&state).await;
            crate::tree_job::obsolete::sweep_obsolete(pool)
                .await
                .unwrap();
        }

        let minted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(pool)
            .await
            .unwrap();
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE mode = 'shadow'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert!(minted <= PER_NODE_CAP, "{minted} decisions minted");
        assert!(runs <= 1, "{runs} shadow runs launched");
    }

    /// Spend brake: a decision `obsolete::verdict` would close gets neither a run nor a claim
    /// row; the sweep order must not spend a plan run on a question about to be closed.
    #[tokio::test]
    async fn launch_decision_run_skips_obsolete_decision() {
        let state = state().await;
        let pool = &state.pool;
        seed_job(pool).await;
        seed_open(pool, "d-obs", "which way?").await;
        assert!(
            !super::super::obsolete::is_obsolete(pool, "d-obs")
                .await
                .unwrap(),
            "the default fixture is a live decision"
        );
        // The node's branch is now past the park, so its open decision is obsolete.
        let mut job = store::load(pool, TREE).await.unwrap().unwrap();
        let mut branch = crate::tree_job::model::Branch::new("api", &[], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        job.manifest.branches.insert("api".to_owned(), branch);
        store::update(pool, &job).await.unwrap();
        assert!(
            super::super::obsolete::is_obsolete(pool, "d-obs")
                .await
                .unwrap(),
            "the branch setup makes it obsolete"
        );

        launch_decision_run(&state, "d-obs", TREE, NODE, "which way?")
            .await
            .unwrap();

        assert_eq!(run_recorded(pool, NODE, "d-obs").await.unwrap(), None);
        let claims: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ?",
        )
        .bind(NODE)
        .bind(DECISION_RUN)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(claims, 0, "no claim row");
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE mode = 'shadow'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(runs, 0, "no run created");
    }

    /// The other side of the brake: a live, eligible decision still gets its one run and claim.
    #[tokio::test]
    async fn launch_decision_run_starts_one_run_for_a_live_decision() {
        let state = state().await;
        let pool = &state.pool;
        seed_job(pool).await;
        seed_open(pool, "d-live", "which way?").await;

        launch_decision_run(&state, "d-live", TREE, NODE, "which way?")
            .await
            .unwrap();

        let recorded = run_recorded(pool, NODE, "d-live").await.unwrap();
        let run_id = recorded.expect("a claim row");
        assert!(
            run_id.parse::<i64>().is_ok(),
            "the claim holds the run id, got {run_id:?}"
        );
        let claims: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ?",
        )
        .bind(NODE)
        .bind(DECISION_RUN)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(claims, 1, "exactly one claim row");
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE mode = 'shadow'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(runs, 1, "exactly one run created");
    }

    #[tokio::test]
    async fn a_run_still_live_is_left_alone() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", "which way?").await;
        let run = seed_run(&state.pool, "running", None).await;
        seed_transition_at(&state.pool, "d-1", &run.to_string(), &stamp(Utc::now())).await;

        decision_run_tick(&state).await;

        assert_eq!(row(&state.pool, "d-1").await.0, "open");
        let result = run_recorded(&state.pool, NODE, "d-1").await.unwrap();
        assert_eq!(result, Some(run.to_string()));
    }

    #[tokio::test]
    async fn a_run_live_past_the_deadline_leaves_the_decision_open_for_the_owner() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", "which way?").await;
        let run = seed_run(&state.pool, "running", None).await;
        seed_transition(&state.pool, "d-1", &run.to_string()).await;

        decision_run_tick(&state).await;
        decision_run_tick(&state).await;

        assert_eq!(row(&state.pool, "d-1").await.0, "open");
        let result = run_recorded(&state.pool, NODE, "d-1").await.unwrap();
        assert_eq!(result.as_deref(), Some(RUN_OWNER));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_admitted_actions_parse() {
        assert_eq!(
            DefaultAction::parse("relaunch_fresh_with_diagnosis"),
            Some(DefaultAction::RelaunchFreshWithDiagnosis)
        );
        assert_eq!(
            DefaultAction::parse("split_remaining_into_new_nodes"),
            Some(DefaultAction::SplitRemainingIntoNewNodes)
        );
        for never in ["drop_branch", "accept_flaky", "accept_test_as_flaky", ""] {
            assert_eq!(DefaultAction::parse(never), None, "{never}");
        }
    }

    #[test]
    fn the_defaults_are_two_hours_one_per_node_three_per_job_on() {
        let config = Config::default();
        assert!(config.enabled);
        assert_eq!(config.deadline_secs, 7200);
        assert_eq!((config.per_node, config.per_job), (1, 3));
    }

    #[test]
    fn the_autonomy_section_overrides_and_bad_text_keeps_the_defaults() {
        let config = Config::from_yaml(
            "autonomy:\n  auto_default: false\n  auto_default_deadline_minutes: 30\n  \
             auto_default_per_node: 2\n  auto_default_per_job: 5\n",
        );
        assert_eq!(
            config,
            Config {
                enabled: false,
                deadline_secs: 1800,
                per_node: 2,
                per_job: 5,
                max_handoffs: 3
            }
        );
        let five = Config::from_yaml("autonomy:\n  max_handoffs: 5\n");
        assert_eq!(five.max_handoffs, 5);
        for bad in ["0", "-2", "many", "1.5"] {
            let text = format!("autonomy:\n  max_handoffs: {bad}\n");
            assert_eq!(Config::from_yaml(&text).max_handoffs, 3, "{bad}");
        }
        assert_eq!(
            Config::from_yaml("nodes:\n  max_depth: 3\n"),
            Config::default()
        );
        assert_eq!(Config::from_yaml(": : :"), Config::default());
        let mistyped = Config::from_yaml("autonomy:\n  auto_default: maybe\n");
        assert!(mistyped.enabled);
    }

    #[test]
    fn the_verdict_applies_a_relaunch_under_the_caps() {
        let config = Config::default();
        assert_eq!(
            verdict(&config, "relaunch_fresh_with_diagnosis", 0, 2),
            Verdict::Apply
        );
    }

    #[test]
    fn the_verdict_stops_at_the_node_cap_and_at_the_job_cap() {
        let config = Config::default();
        let relaunch = "relaunch_fresh_with_diagnosis";
        assert_eq!(verdict(&config, relaunch, 1, 1), Verdict::NodeCapped);
        assert_eq!(verdict(&config, relaunch, 0, 3), Verdict::JobCapped);
    }

    #[test]
    fn the_kill_switch_wins_over_everything() {
        let config = Config {
            enabled: false,
            ..Config::default()
        };
        assert_eq!(
            verdict(&config, "relaunch_fresh_with_diagnosis", 0, 0),
            Verdict::Disabled
        );
    }

    #[test]
    fn a_split_or_an_unknown_action_is_not_applied() {
        let config = Config::default();
        for action in [
            "split_remaining_into_new_nodes",
            "drop_branch",
            "accept_flaky",
        ] {
            assert_eq!(
                verdict(&config, action, 0, 0),
                Verdict::NotApplicable,
                "{action}"
            );
        }
    }

    // ----- database -----

    use crate::tree_job::model::Manifest;
    use crate::tree_job::store::TreeJob;

    const TREE: &str = "ad-job";
    const NODE: &str = "ad-node";
    const OLD: &str = "2020-01-01T00:00:00+00:00";
    const RELAUNCH: &str = "relaunch_fresh_with_diagnosis";

    async fn seed_job(pool: &SqlitePool) {
        let manifest = Manifest::new(TREE, "feat/ad", "Default it", "C:/nowhere", &[]);
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: "ad-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/ad".to_owned()),
            goal: "Default it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: OLD.to_owned(),
            updated_at: OLD.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
    }

    /// An open decision on `node`; `due` and `action` set its default when given.
    async fn seed_open(pool: &SqlitePool, id: &str, node: &str, due: Option<&str>, action: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status,
                                    default_action, default_due, default_evidence)
             VALUES (?, ?, ?, 'which way?', NULL, 'agent', ?, 'open', ?, ?, 'two crashes')",
        )
        .bind(id)
        .bind(TREE)
        .bind(node)
        .bind(OLD)
        .bind(due.map(|_| action))
        .bind(due)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_applied(pool: &SqlitePool, id: &str, node: &str) {
        seed_open(pool, id, node, None, RELAUNCH).await;
        sqlx::query(
            "UPDATE decisions SET status = 'answered', origin = ?, answer = 'x' WHERE id = ?",
        )
        .bind(ORIGIN)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn status_of(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, origin, default_action FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn state() -> AppState {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(std::time::Duration::from_secs(60)),
            std::time::Duration::from_secs(600),
        )
        .await;
        state
    }

    async fn auto_default_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ? ORDER BY id")
            .bind(FEED_KIND)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn attach_sets_the_action_the_deadline_and_the_evidence_once() {
        let pool = crate::testdb::fresh_pool().await;
        seed_job(&pool).await;
        seed_open(&pool, "d-1", NODE, None, RELAUNCH).await;

        let first = attach(
            &pool,
            "d-1",
            DefaultAction::RelaunchFreshWithDiagnosis,
            "evidence",
        )
        .await
        .unwrap();
        let again = attach(
            &pool,
            "d-1",
            DefaultAction::SplitRemainingIntoNewNodes,
            "other",
        )
        .await
        .unwrap();

        assert!(first);
        assert!(!again, "a decision keeps its first default");
        let (action, due, evidence): (String, String, String) = sqlx::query_as(
            "SELECT default_action, default_due, default_evidence FROM decisions WHERE id = 'd-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(action, RELAUNCH);
        assert_eq!(evidence, "evidence");
        let due = chrono::DateTime::parse_from_rfc3339(&due).unwrap();
        let wait = (due.with_timezone(&Utc) - Utc::now()).num_seconds();
        assert!((7100..=7200).contains(&wait), "two hours ahead, got {wait}");
    }

    #[tokio::test]
    async fn attach_announces_the_default_and_its_deadline_in_the_feed_once() {
        let pool = crate::testdb::fresh_pool().await;
        seed_job(&pool).await;
        seed_open(&pool, "d-1", NODE, None, RELAUNCH).await;

        attach(
            &pool,
            "d-1",
            DefaultAction::RelaunchFreshWithDiagnosis,
            "two crashes",
        )
        .await
        .unwrap();
        attach(
            &pool,
            "d-1",
            DefaultAction::SplitRemainingIntoNewNodes,
            "other",
        )
        .await
        .unwrap();

        let due: String = sqlx::query_scalar("SELECT default_due FROM decisions WHERE id = 'd-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let lines = auto_default_lines(&pool).await;
        assert_eq!(
            lines.len(),
            1,
            "a refused attach announces nothing: {lines:?}"
        );
        let line = &lines[0];
        assert!(line.contains("default declared"), "{line}");
        assert!(line.contains("which way?"), "{line}");
        assert!(line.contains(NODE), "{line}");
        assert!(line.contains(&due), "the deadline is shown: {line}");
        assert!(line.contains("fresh context"), "{line}");
        assert!(line.contains("two crashes"), "{line}");
    }

    #[tokio::test]
    async fn attach_refuses_an_ownerless_or_answered_decision() {
        let pool = crate::testdb::fresh_pool().await;
        seed_job(&pool).await;
        seed_applied(&pool, "d-done", NODE).await;
        decisions::ask_ownerless(&pool, "ticket-1", "park?")
            .await
            .unwrap();

        let answered = attach(
            &pool,
            "d-done",
            DefaultAction::RelaunchFreshWithDiagnosis,
            "e",
        )
        .await;
        let ownerless = attach(
            &pool,
            "ticket-1",
            DefaultAction::RelaunchFreshWithDiagnosis,
            "e",
        )
        .await;
        let unknown = attach(
            &pool,
            "nope",
            DefaultAction::RelaunchFreshWithDiagnosis,
            "e",
        )
        .await;

        assert!(!answered.unwrap());
        assert!(!ownerless.unwrap());
        assert!(!unknown.unwrap());
    }

    #[tokio::test]
    async fn the_sweep_applies_an_expired_default_as_an_answer_and_writes_the_feed_line() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", NODE, Some(OLD), RELAUNCH).await;

        sweep(&state).await;

        let (status, origin, _) = status_of(&state.pool, "d-1").await;
        assert_eq!(
            (status.as_str(), origin.as_deref()),
            ("answered", Some(ORIGIN))
        );
        let lines = auto_default_lines(&state.pool).await;
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("which way?"), "{}", lines[0]);
        assert!(lines[0].contains("two crashes"), "{}", lines[0]);
        assert!(lines[0].contains("fresh context"), "{}", lines[0]);
    }

    #[tokio::test]
    async fn the_sweep_leaves_a_default_that_is_not_due_yet() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(
            &state.pool,
            "d-1",
            NODE,
            Some("2999-01-01T00:00:00+00:00"),
            RELAUNCH,
        )
        .await;

        sweep(&state).await;

        assert_eq!(status_of(&state.pool, "d-1").await.0, "open");
        assert!(auto_default_lines(&state.pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_sweep_never_answers_a_question_without_a_default() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", NODE, None, RELAUNCH).await;

        sweep(&state).await;

        assert_eq!(status_of(&state.pool, "d-1").await.0, "open");
    }

    #[tokio::test]
    async fn the_node_cap_clears_the_second_default_and_the_question_waits_for_the_owner() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_applied(&state.pool, "d-old", NODE).await;
        seed_open(&state.pool, "d-2", NODE, Some(OLD), RELAUNCH).await;

        sweep(&state).await;

        let (status, _, action) = status_of(&state.pool, "d-2").await;
        assert_eq!(status, "open");
        assert_eq!(action, None, "no default is left to wait for");
        assert!(auto_default_lines(&state.pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_job_cap_stops_a_fourth_default_on_another_node() {
        let state = state().await;
        seed_job(&state.pool).await;
        for (id, node) in [("d-a", "n-a"), ("d-b", "n-b"), ("d-c", "n-c")] {
            seed_applied(&state.pool, id, node).await;
        }
        seed_open(&state.pool, "d-4", "n-d", Some(OLD), RELAUNCH).await;

        sweep(&state).await;

        let (status, _, action) = status_of(&state.pool, "d-4").await;
        assert_eq!((status.as_str(), action), ("open", None));
    }

    #[tokio::test]
    async fn the_sweep_keeps_a_split_default_for_the_owner() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(
            &state.pool,
            "d-1",
            NODE,
            Some(OLD),
            "split_remaining_into_new_nodes",
        )
        .await;

        sweep(&state).await;

        assert_eq!(status_of(&state.pool, "d-1").await.0, "open");
        assert!(auto_default_lines(&state.pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_kill_switch_in_speed_yaml_stops_the_sweep() {
        let state = state().await;
        let root = tempfile::tempdir().unwrap();
        let workflow = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "autonomy:\n  auto_default: false\n",
        )
        .unwrap();
        let mut manifest = Manifest::new(
            TREE,
            "feat/ad",
            "Default it",
            &root.path().to_string_lossy(),
            &[],
        );
        manifest.state = "open".to_owned();
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: "ad-root".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "Default it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: OLD.to_owned(),
            updated_at: OLD.to_owned(),
        };
        store::save(&state.pool, &job).await.unwrap();
        seed_open(&state.pool, "d-1", NODE, Some(OLD), RELAUNCH).await;

        sweep(&state).await;

        assert_eq!(status_of(&state.pool, "d-1").await.0, "open");
        assert!(auto_default_lines(&state.pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_kill_switch_in_speed_yaml_attaches_and_announces_no_default() {
        let pool = crate::testdb::fresh_pool().await;
        let root = tempfile::tempdir().unwrap();
        let workflow = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "autonomy:\n  auto_default: false\n",
        )
        .unwrap();
        let manifest = Manifest::new(
            TREE,
            "feat/ad",
            "Default it",
            &root.path().to_string_lossy(),
            &[],
        );
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: "ad-root".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "Default it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: OLD.to_owned(),
            updated_at: OLD.to_owned(),
        };
        store::save(&pool, &job).await.unwrap();
        seed_open(&pool, "d-1", NODE, None, RELAUNCH).await;

        let attached = attach(&pool, "d-1", DefaultAction::RelaunchFreshWithDiagnosis, "e")
            .await
            .unwrap();

        assert!(!attached);
        let stored: Option<String> =
            sqlx::query_scalar("SELECT default_action FROM decisions WHERE id = 'd-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, None, "no default is stored");
        assert!(auto_default_lines(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn an_owner_answer_before_the_sweep_wins() {
        let state = state().await;
        seed_job(&state.pool).await;
        seed_open(&state.pool, "d-1", NODE, Some(OLD), RELAUNCH).await;
        decisions::answer(&state.pool, "d-1", "do it my way", "owner")
            .await
            .unwrap();

        sweep(&state).await;

        let (_, origin, _) = status_of(&state.pool, "d-1").await;
        assert_eq!(origin.as_deref(), Some("owner"));
        assert!(auto_default_lines(&state.pool).await.is_empty());
    }
}
