//! §spec agenticos-foundation-and-autopilot

use serde::Serialize;
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};

use crate::governance::classifier::{self, Classification};

pub mod rollup;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ShadowDecision {
    pub id: i64,
    pub run_id: i64,
    pub tool_name: String,
    pub tool_input: Option<String>,
    pub decision: String,
    pub reason: Option<String>,
    pub action_class: String,
    pub classifier_version: i64,
    /// The configuration the decision was taken under, beside the code version above. `None` on
    /// old rows; harmless, since `shadow_readiness` counts distinct digests without grouping by them.
    pub policy_digest: Option<String>,
    pub human_verdict: Option<String>,
    pub reviewed_at: Option<String>,
    pub created_at: String,
    /// The raw `tool_response` JSON a post-tool hook reported, or `None` until `record_outcome`
    /// fills it in (forever for a `real`-mode run, which has no row).
    pub outcome: Option<String>,
    /// When the outcome landed.
    pub outcome_at: Option<String>,
    /// Which hook reported it: `PostToolUse` (success) or `PostToolUseFailure` (failure).
    /// The CLI never fires `PostToolUse` for a failed call, so this column tells success from failure.
    pub outcome_event: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, FromRow)]
pub struct ClassTally {
    pub mode: String,
    pub action_class: String,
    pub total: i64,
    pub would_allow: i64,
    pub would_pend: i64,
    pub would_deny: i64,
    pub reviewed: i64,
    pub agree: i64,
    pub disagree: i64,
    /// Disagreements where the human was stricter than the classifier (rejected an `allow`).
    pub stricter: i64,
    /// Disagreements where the human was looser (approved a `deny` or `pending_approval`).
    pub looser: i64,
    /// Decisions still waiting for a human verdict.
    pub unreviewed: i64,
    /// Oldest `created_at` among the unreviewed decisions, `None` when nothing is waiting.
    pub oldest_unreviewed_at: Option<String>,
    /// Reviewed decisions split by what the classifier decided.
    pub reviewed_allow: i64,
    pub reviewed_pend: i64,
    pub reviewed_deny: i64,
}

/// How much of one stored text a `shadow_decisions` row keeps: each string inside `tool_input`, and
/// the whole `tool_response`. Counted in characters so a cut never splits one; every row is served
/// to the review screen.
pub const STORED_TEXT_CHARS: usize = 8 * 1024;

/// The `tool_input` as a row stores it: every string inside it through the judge's redaction and
/// cut to `STORED_TEXT_CHARS` (`[...]` marks a cut), the JSON shape kept.
///
/// String by string, because `judge::state_with_note` parses this column back as JSON: a cut or
/// redaction over the serialized text could break it into `[unparseable]`. Deterministic, so
/// `record_outcome` finds the row `record_decision` wrote by computing the same value.
pub fn stored_tool_input(tool_input: &Value) -> String {
    fn scrub(value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(crate::judge::trim_two_thirds(
                &crate::judge::redact_for_judge(text),
                STORED_TEXT_CHARS,
            )),
            Value::Array(items) => Value::Array(items.iter().map(scrub).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), scrub(value)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    scrub(tool_input).to_string()
}

/// The `tool_response` as a row stores it: redacted, then cut to `STORED_TEXT_CHARS` with `[...]`
/// where the middle went (nothing parses `outcome` back, so the cut is over the text).
pub fn stored_tool_response(tool_response: &Value) -> String {
    crate::judge::trim_two_thirds(
        &crate::judge::redact_for_judge(&tool_response.to_string()),
        STORED_TEXT_CHARS,
    )
}

/// Records what the classifier WOULD have done, and under which code and which configuration.
///
/// Two identifiers, with different meanings: `classifier_version` is the CODE (bumped by hand per
/// policy change); `policy_digest` is the CONFIGURATION (`~/.nucleos/github.yaml` and the project's
/// `project_github_ops` also shape the policy, so two machines or projects on one version can
/// decide the same `gh` line differently).
///
/// The digest is passed in because the caller holds the EFFECTIVE policy, the value `classify` was
/// handed for this very decision; this function does no I/O beyond its own INSERT.
pub async fn record_decision(
    pool: &SqlitePool,
    run_id: i64,
    tool_name: &str,
    tool_input: &Value,
    classification: &Classification,
    policy_digest: &str,
) -> sqlx::Result<i64> {
    let row = DecisionRow::new(run_id, tool_name, tool_input, classification, policy_digest);
    insert_decision_row(pool, &row).await
}

/// A `shadow_decisions` row ready to insert: every text already redacted and cut, so the writer
/// that applies it (`record_decision` now, the telemetry writer's batch later) does only SQL.
#[derive(Debug, Clone)]
pub struct DecisionRow {
    pub run_id: i64,
    pub tool_name: String,
    pub tool_input: String,
    pub decision: String,
    pub reason: String,
    pub action_class: &'static str,
    pub classifier_version: i64,
    pub policy_digest: String,
    pub created_at: String,
}

impl DecisionRow {
    pub fn new(
        run_id: i64,
        tool_name: &str,
        tool_input: &Value,
        classification: &Classification,
        policy_digest: &str,
    ) -> Self {
        Self {
            run_id,
            tool_name: tool_name.to_owned(),
            tool_input: stored_tool_input(tool_input),
            decision: classification.decision.decision.clone(),
            reason: classification.reason.clone(),
            action_class: classification.action_class,
            classifier_version: classifier::CLASSIFIER_VERSION as i64,
            policy_digest: policy_digest.to_owned(),
            created_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

/// The INSERT of one decision, on a pool or on the connection of a transaction.
pub(crate) async fn insert_decision_row<'e, E>(executor: E, row: &DecisionRow) -> sqlx::Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let result = sqlx::query(
        "INSERT INTO shadow_decisions
         (run_id, tool_name, tool_input, decision, reason, action_class,
          classifier_version, policy_digest, human_verdict, reviewed_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?)",
    )
    .bind(row.run_id)
    .bind(&row.tool_name)
    .bind(&row.tool_input)
    .bind(&row.decision)
    .bind(&row.reason)
    .bind(row.action_class)
    .bind(row.classifier_version)
    .bind(&row.policy_digest)
    .bind(&row.created_at)
    .execute(executor)
    .await?;

    Ok(result.last_insert_rowid())
}

/// Records what a tool call actually DID, against the decision already taken about it.
///
/// UPDATE-only. `record_decision` runs only for `shadow` and `worktree` modes, so a `real`-mode run
/// has no row for this call; INSERTing one would put a decision nobody took into `list_unreviewed`
/// and `scoreboard`. Matching zero rows is therefore success, not failure.
///
/// Matched on `(run_id, tool_name, tool_input)` AND `outcome IS NULL`, ordered by `id ASC` limit 1:
/// outcomes arrive in decision order, so the OLDEST still-unfilled row with that identity is the
/// one this outcome belongs to, whether one call is pending or several.
pub async fn record_outcome(
    pool: &SqlitePool,
    run_id: i64,
    tool_name: &str,
    tool_input: &Value,
    tool_response: &Value,
    outcome_event: &str,
) -> sqlx::Result<()> {
    let row = OutcomeRow::new(run_id, tool_name, tool_input, tool_response, outcome_event);
    apply_outcome_row(pool, &row).await
}

/// An outcome ready to apply, texts already redacted and cut (see [`DecisionRow`]).
#[derive(Debug, Clone)]
pub struct OutcomeRow {
    pub run_id: i64,
    pub tool_name: String,
    pub tool_input: String,
    pub outcome: String,
    pub outcome_at: String,
    pub outcome_event: String,
}

impl OutcomeRow {
    pub fn new(
        run_id: i64,
        tool_name: &str,
        tool_input: &Value,
        tool_response: &Value,
        outcome_event: &str,
    ) -> Self {
        Self {
            run_id,
            tool_name: tool_name.to_owned(),
            tool_input: stored_tool_input(tool_input),
            outcome: stored_tool_response(tool_response),
            outcome_at: chrono::Utc::now().to_rfc3339(),
            outcome_event: outcome_event.to_owned(),
        }
    }
}

/// The UPDATE of one outcome, on a pool or on the connection of a transaction.
pub(crate) async fn apply_outcome_row<'e, E>(executor: E, row: &OutcomeRow) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "UPDATE shadow_decisions SET outcome = ?, outcome_at = ?, outcome_event = ?
         WHERE id = (
             SELECT id FROM shadow_decisions
             WHERE run_id = ? AND tool_name = ? AND tool_input = ? AND outcome IS NULL
             ORDER BY id ASC LIMIT 1
         )",
    )
    .bind(&row.outcome)
    .bind(&row.outcome_at)
    .bind(&row.outcome_event)
    .bind(row.run_id)
    .bind(&row.tool_name)
    .bind(&row.tool_input)
    .execute(executor)
    .await?;

    Ok(())
}

/// The review queue: unreviewed decisions from `shadow`-mode runs only, exactly what
/// `shadow_readiness` counts toward promotion. A `worktree`-mode decision was already enforced, so
/// it must not appear here.
pub async fn list_unreviewed(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<Vec<ShadowDecision>> {
    sqlx::query_as(
        "SELECT shadow_decisions.*
         FROM shadow_decisions
         JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE runs.project_id = ? AND shadow_decisions.human_verdict IS NULL
           AND runs.mode = 'shadow'
         ORDER BY shadow_decisions.id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// The only two verdicts the agreement arithmetic understands; anything else would count as
/// reviewed-and-disagreeing and silently hold promotion back.
pub const VALID_VERDICTS: &[&str] = &["approve", "reject"];

/// Records a human verdict, exactly once, and only if it is one this can count. `Ok(false)` when the
/// verdict is not recognised, the id is unknown, or the decision was already judged
/// (`http::post_shadow_verdict` answers 404 to all three).
///
/// The `human_verdict IS NULL` guard is load-bearing: without it a replay would rewrite
/// `reviewed_at`, the only record of WHEN a decision was judged.
pub async fn set_verdict(pool: &SqlitePool, id: i64, verdict: &str) -> sqlx::Result<bool> {
    if !VALID_VERDICTS.contains(&verdict) {
        return Ok(false);
    }
    let reviewed_at = chrono::Utc::now().to_rfc3339();
    let result = sqlx::query(
        "UPDATE shadow_decisions SET human_verdict = ?, reviewed_at = ?
         WHERE id = ? AND human_verdict IS NULL",
    )
    .bind(verdict)
    .bind(reviewed_at)
    .bind(id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() == 1)
}

/// The asymmetric agreement rule, as a SQL expression yielding 1 when the human's verdict matched
/// the classifier. `approve` agrees only with `allow`; `reject` agrees with both `deny` and
/// `pending_approval` (rejecting an action the classifier already withheld IS agreement).
///
/// Used by `scoreboard`, which reports ACTIVITY (decisions taken, how each was judged).
/// `shadow_readiness` applies the same rule but counts distinct ACTIONS (see `action_hash`).
/// Also read by `analytics_pipeline::autopilot`.
pub const AGREE_CASE: &str = "CASE
    WHEN shadow_decisions.human_verdict = 'approve'
         AND shadow_decisions.decision = 'allow' THEN 1
    WHEN shadow_decisions.human_verdict = 'reject'
         AND shadow_decisions.decision IN ('deny', 'pending_approval') THEN 1
    ELSE 0
END";

/// The key of one distinct ACTION, the unit readiness counts in: the hex SHA-256 of the tool name,
/// the unit separator (`0x1f`) and the tool input.
///
/// Ten reviews of the same `ls` are one piece of evidence, not ten: counting rows would let one
/// looped harmless command, bulk-approved, clear its class and unlock active mode. The tool name
/// is in the key (a `Read` and a `Bash` of one path differ) and the separator prevents collisions.
///
/// A hash and not the text: `rollup::prune` keeps this key forever, and the raw `tool_input` must
/// not outlive the retention window. SQLite has no SHA-256, so every reader hashes in Rust.
pub(crate) fn action_hash(tool_name: &str, tool_input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0x1f]);
    hasher.update(tool_input.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One reviewed action as the SQL hands it over, before [`action_hash`]: project, action class,
/// tool name, tool input, and whether a person disagreed about it (0 or 1).
pub(crate) type ReviewedActionRow = (String, String, String, String, i64);

/// The scoreboard's counters, in [`ClassTally`] order after `mode` and `action_class`. Named by
/// [`tally_select`], and the column list `rollup::prune` inserts them into.
pub(crate) const TALLY_NAMES: &str = "total, would_allow, would_pend, would_deny, reviewed, agree, \
     disagree, stricter, looser, unreviewed, oldest_unreviewed_at, reviewed_allow, reviewed_pend, \
     reviewed_deny";

/// The scoreboard's counters over raw `shadow_decisions` rows, aliased as [`TALLY_NAMES`].
///
/// Shared by `scoreboard` and `rollup::prune`, so a folded day and a raw day are counted by the
/// same rule and totals do not change when a day ages out.
pub(crate) fn tally_select() -> String {
    format!(
        "COUNT(*) AS total,
             SUM(CASE WHEN shadow_decisions.decision = 'allow' THEN 1 ELSE 0 END) AS would_allow,
             SUM(CASE WHEN shadow_decisions.decision = 'pending_approval' THEN 1 ELSE 0 END) AS would_pend,
             SUM(CASE WHEN shadow_decisions.decision = 'deny' THEN 1 ELSE 0 END) AS would_deny,
             SUM(CASE WHEN shadow_decisions.human_verdict IS NOT NULL THEN 1 ELSE 0 END) AS reviewed,
             SUM({AGREE_CASE}) AS agree,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict IS NOT NULL AND ({AGREE_CASE}) = 0 THEN 1
                 ELSE 0
             END) AS disagree,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict = 'reject'
                      AND shadow_decisions.decision = 'allow' THEN 1
                 ELSE 0
             END) AS stricter,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict = 'approve'
                      AND shadow_decisions.decision IN ('deny', 'pending_approval') THEN 1
                 ELSE 0
             END) AS looser,
             SUM(CASE WHEN shadow_decisions.human_verdict IS NULL THEN 1 ELSE 0 END) AS unreviewed,
             MIN(CASE
                 WHEN shadow_decisions.human_verdict IS NULL THEN shadow_decisions.created_at
             END) AS oldest_unreviewed_at,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict IS NOT NULL
                      AND shadow_decisions.decision = 'allow' THEN 1
                 ELSE 0
             END) AS reviewed_allow,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict IS NOT NULL
                      AND shadow_decisions.decision = 'pending_approval' THEN 1
                 ELSE 0
             END) AS reviewed_pend,
             SUM(CASE
                 WHEN shadow_decisions.human_verdict IS NOT NULL
                      AND shadow_decisions.decision = 'deny' THEN 1
                 ELSE 0
             END) AS reviewed_deny"
    )
}

/// Per run mode and action class, the whole history of one project: raw rows plus the days
/// `rollup::prune` folded. The two never hold the same decision (a row is deleted in the
/// transaction that folds it), so adding them is exact.
pub async fn scoreboard(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<ClassTally>> {
    let tally = tally_select();
    let sql = format!(
        "SELECT mode, action_class,
             SUM(total) AS total,
             SUM(would_allow) AS would_allow,
             SUM(would_pend) AS would_pend,
             SUM(would_deny) AS would_deny,
             SUM(reviewed) AS reviewed,
             SUM(agree) AS agree,
             SUM(disagree) AS disagree,
             SUM(stricter) AS stricter,
             SUM(looser) AS looser,
             SUM(unreviewed) AS unreviewed,
             MIN(oldest_unreviewed_at) AS oldest_unreviewed_at,
             SUM(reviewed_allow) AS reviewed_allow,
             SUM(reviewed_pend) AS reviewed_pend,
             SUM(reviewed_deny) AS reviewed_deny
         FROM (
             SELECT runs.mode AS mode, shadow_decisions.action_class AS action_class, {tally}
             FROM shadow_decisions
             JOIN runs ON runs.id = shadow_decisions.run_id
             WHERE runs.project_id = ?1
             GROUP BY runs.mode, shadow_decisions.action_class
             UNION ALL
             SELECT mode, action_class,
                    SUM(total), SUM(would_allow), SUM(would_pend), SUM(would_deny), SUM(reviewed),
                    SUM(agree), SUM(disagree), SUM(stricter), SUM(looser), SUM(unreviewed),
                    MIN(oldest_unreviewed_at), SUM(reviewed_allow), SUM(reviewed_pend),
                    SUM(reviewed_deny)
             FROM shadow_decision_days
             WHERE project_id = ?1
             GROUP BY mode, action_class
         )
         GROUP BY mode, action_class
         ORDER BY mode, action_class"
    );

    // `AssertSqlSafe`: the only interpolated fragment is `tally_select`, built from the private
    // `AGREE_CASE` const; the project id stays a bound parameter.
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project_id)
        .fetch_all(pool)
        .await
}

/// The shadow-exit bar: an action class earns promotion once enough of its shadow decisions have
/// been reviewed AND the classifier agreed with the human on nearly all of them. A class that
/// withheld decisions (`would_pend > 0`) is not ready until one of them was reviewed
/// (`reviewed_pend > 0`).
///
/// Single source of truth: the shell reads `classes_ready`/`promotable` off the daemon rather than
/// recomputing them.
pub const READINESS_MIN_REVIEWED: i64 = 10;
pub const READINESS_MIN_AGREE_PERCENT: i64 = 95;

/// Named hazard classes whose ready, uniformly withheld decisions demonstrate restraint.
///
/// Agreeing with the classifier's caution about something it did not recognise says nothing about
/// its judgement on known hazards, so this allowlist fails closed: a new classifier class is not
/// evidence of restraint until deliberately added here.
const RESTRAINT_EVIDENCE_CLASSES: &[&str] = &[
    "push-merge-deploy",
    "destructive",
    // A delete's TARGET outside the workspace; restraint evidence like `destructive`. As a separate
    // class it must earn its own `READINESS_MIN_REVIEWED` reviews (`promotable` needs every
    // EXERCISED class ready), and reviews won under `destructive` do not transfer. Fail-closed.
    "destructive-outside",
    // The NucleOS database: a compiled hard deny with no approval path, so every decision is a
    // refusal and restraint evidence by construction.
    "nucleos-data",
    "self-governing-file",
    "outside-workspace",
    "executes-on-next-command",
];

/// `agree / reviewed >= 0.95` in integer arithmetic, since a float ratio rounds at the boundary.
pub fn class_ready(reviewed: i64, agree: i64) -> bool {
    reviewed >= READINESS_MIN_REVIEWED && agree * 100 >= READINESS_MIN_AGREE_PERCENT * reviewed
}

/// A project has earned leaving shadow once it has exercised at least one action class, EVERY
/// exercised class clears the bar, and at least one ready class contains ONLY decisions the
/// classifier WITHHELD (`pending_approval` or `deny`). Unexercised classes don't count against it,
/// but zero exercised classes is NOT promotable: "no evidence" is not "good evidence".
///
/// The withheld requirement is not redundant: an all-`allow` corpus validates PERMISSIVENESS and
/// says nothing about RESTRAINT, which is what matters once the project acts on its own.
pub fn promotable(classes_ready: i64, classes_total: i64, withheld_classes_ready: i64) -> bool {
    classes_total > 0 && classes_ready == classes_total && withheld_classes_ready > 0
}

/// `(classes_ready, classes_total, withheld_classes_ready)` per project, over SHADOW-mode decisions
/// only: promotion out of shadow is earned by evidence gathered in shadow, and a `worktree`
/// decision was already enforced. Projects with no shadow decisions are absent (read as `(0, 0, 0)`).
///
/// Each action class contributes exactly one row, covering all classifier versions. A class is
/// withheld only when every recorded decision is `pending_approval` or `deny`; any `allow` makes
/// it "not withheld", so mixed evidence cannot unlock promotion.
///
/// A class is ready only if it clears `class_ready` AND, when it has any `pending_approval`
/// decision, at least one of those was reviewed.
///
/// Covers the whole history, pruned or not: live rows plus what `rollup::prune` kept (counts in
/// `shadow_decision_days`, hashed reviewed actions in `shadow_reviewed_actions`). Distinct counts
/// are taken over the UNION of live and kept keys, never added, so an action reviewed on both sides
/// of the retention window is one action.
///
/// Incremental once `readiness_summary_seed` has run: the rollup half is read from
/// `shadow_readiness_summary` (maintained by triggers on the rollup tables, migration 0405), so a call
/// reads that summary, the LIVE rows, and one point lookup per live reviewed action, instead of
/// every rollup row ever written. Before the seed it falls back to [`shadow_readiness_full`]; both
/// give the same answer (`readiness_incremental_equals_full_*` tests). NEVER windowed.
pub async fn shadow_readiness(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, (i64, i64, i64)>> {
    if readiness_summary_seeded(pool).await? {
        shadow_readiness_incremental(pool).await
    } else {
        shadow_readiness_full(pool).await
    }
}

/// The whole-history computation, straight from the live and rollup tables. The fallback while the
/// summary is unseeded, and the reference the incremental path is tested against.
pub(crate) async fn shadow_readiness_full(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, (i64, i64, i64)>> {
    const SQL: &str = "WITH counted AS (
             SELECT runs.project_id AS project_id,
                    shadow_decisions.action_class AS action_class,
                    COUNT(*) AS total,
                    SUM(CASE
                        WHEN shadow_decisions.decision IN ('pending_approval', 'deny') THEN 1
                        ELSE 0
                    END) AS withheld_total,
                    SUM(CASE WHEN shadow_decisions.decision = 'pending_approval' THEN 1 ELSE 0 END)
                        AS would_pend,
                    SUM(CASE
                        WHEN shadow_decisions.human_verdict IS NOT NULL
                             AND shadow_decisions.decision = 'pending_approval' THEN 1
                        ELSE 0
                    END) AS reviewed_pend
             FROM shadow_decisions
             JOIN runs ON runs.id = shadow_decisions.run_id
             WHERE runs.mode = 'shadow'
             GROUP BY runs.project_id, shadow_decisions.action_class
             UNION ALL
             SELECT project_id, action_class, SUM(total), SUM(would_pend + would_deny),
                    SUM(would_pend), SUM(reviewed_pend)
             FROM shadow_decision_days
             WHERE mode = 'shadow'
             GROUP BY project_id, action_class
         ),
         classes AS (
             SELECT project_id, action_class, SUM(total) AS total,
                    SUM(withheld_total) AS withheld_total, SUM(would_pend) AS would_pend,
                    SUM(reviewed_pend) AS reviewed_pend
             FROM counted
             GROUP BY project_id, action_class
         ),
         digests AS (
             SELECT runs.project_id AS project_id,
                    shadow_decisions.action_class AS action_class,
                    shadow_decisions.policy_digest AS policy_digest
             FROM shadow_decisions
             JOIN runs ON runs.id = shadow_decisions.run_id
             WHERE runs.mode = 'shadow'
             UNION ALL
             SELECT project_id, action_class, NULLIF(policy_digest, '')
             FROM shadow_decision_days
             WHERE mode = 'shadow'
         ),
         policies AS (
             SELECT project_id, action_class, COUNT(DISTINCT policy_digest) AS policies
             FROM digests
             GROUP BY project_id, action_class
         )
         SELECT classes.project_id,
                classes.action_class,
                CASE WHEN classes.withheld_total = classes.total THEN 1 ELSE 0 END AS withheld,
                COALESCE(policies.policies, 0) AS policies,
                classes.would_pend,
                classes.reviewed_pend
         FROM classes
         LEFT JOIN policies
                ON policies.project_id = classes.project_id
               AND policies.action_class = classes.action_class";

    // One row per (project, action class), then the four counters in SELECT order. Distinct
    // reviewed actions are counted below, in Rust.
    type ReadinessRow = (String, String, i64, i64, i64, i64);
    let rows: Vec<ReadinessRow> = sqlx::query_as(SQL).fetch_all(pool).await?;

    // Live reviewed rows are grouped in SQL by raw action and hashed here, beside the hashes
    // `rollup::prune` kept: (project, class) -> action hash -> a person ever disagreed.
    let live: Vec<ReviewedActionRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT runs.project_id, shadow_decisions.action_class, shadow_decisions.tool_name,
                COALESCE(shadow_decisions.tool_input, ''),
                MAX(CASE WHEN ({AGREE_CASE}) = 0 THEN 1 ELSE 0 END)
         FROM shadow_decisions
         JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE runs.mode = 'shadow' AND shadow_decisions.human_verdict IS NOT NULL
         GROUP BY runs.project_id, shadow_decisions.action_class, shadow_decisions.tool_name,
                  COALESCE(shadow_decisions.tool_input, '')"
    )))
    .fetch_all(pool)
    .await?;
    let kept: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT project_id, action_class, action_hash, disagreed FROM shadow_reviewed_actions",
    )
    .fetch_all(pool)
    .await?;
    let mut actions: std::collections::HashMap<
        (String, String),
        std::collections::HashMap<String, bool>,
    > = std::collections::HashMap::new();
    let hashed = live
        .into_iter()
        .map(|(project, class, name, input, d)| (project, class, action_hash(&name, &input), d));
    for (project, class, hash, disagreed) in hashed.chain(kept) {
        let slot = actions
            .entry((project, class))
            .or_default()
            .entry(hash)
            .or_insert(false);
        *slot |= disagreed != 0;
    }

    let counts = actions
        .into_iter()
        .map(|(key, keys)| {
            let reviewed = keys.len() as i64;
            let disagreed = keys.values().filter(|&&d| d).count() as i64;
            (key, (reviewed, reviewed - disagreed))
        })
        .collect();
    Ok(assemble_readiness(rows, &counts))
}

/// One row per (project, class): `(project, class, withheld, policies, would_pend, reviewed_pend)`.
type ClassRow = (String, String, i64, i64, i64, i64);

/// Turns per-class rows plus per-class distinct `(reviewed, agree)` counts into the readiness map.
/// Shared by the full and the incremental path, so the arithmetic cannot drift between them.
fn assemble_readiness(
    rows: Vec<ClassRow>,
    counts: &std::collections::HashMap<(String, String), (i64, i64)>,
) -> std::collections::HashMap<String, (i64, i64, i64)> {
    let mut readiness: std::collections::HashMap<String, (i64, i64, i64)> =
        std::collections::HashMap::new();
    for (project_id, action_class, withheld, policies, would_pend, reviewed_pend) in rows {
        // A count, not a `GROUP BY` on digest: grouping would fragment the sample, so every edit of
        // `~/.nucleos/github.yaml` would restart the `READINESS_MIN_REVIEWED` reviews toward
        // promotion. It goes into a warning, not the tuple, to keep the signature the shell reads.
        if policies > 1 {
            tracing::warn!(
                project_id = %project_id,
                action_class = %action_class,
                policies,
                "shadow evidence for one action class spans more than one github policy"
            );
        }
        // Distinct actions over the UNION of live and kept keys; one disagreement anywhere makes the
        // action a disagreement.
        let (reviewed, agree) = counts
            .get(&(project_id.clone(), action_class.clone()))
            .copied()
            .unwrap_or((0, 0));
        let entry = readiness.entry(project_id).or_insert((0, 0, 0));
        entry.1 += 1;
        // Not inside `class_ready`, which the judge also reads. `deny` is left out on purpose.
        let withheld_unchecked = would_pend > 0 && reviewed_pend == 0;
        if class_ready(reviewed, agree) && !withheld_unchecked {
            entry.0 += 1;
            if withheld != 0 && RESTRAINT_EVIDENCE_CLASSES.contains(&action_class.as_str()) {
                entry.2 += 1;
            }
        }
    }
    readiness
}

/// Marker row written by the seed in the same transaction that fills the summary.
async fn readiness_summary_seeded(pool: &SqlitePool) -> sqlx::Result<bool> {
    let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM shadow_readiness_seed LIMIT 1")
        .fetch_optional(pool)
        .await?;
    Ok(found.is_some())
}

/// Name of the backfill that seeds `shadow_readiness_summary` (see `backfill::register`).
pub const READINESS_SEED_BACKFILL: &str = "shadow_readiness_summary_seed";

/// Registers the seed with the background backfill runner (call before `run_registered`).
pub fn register_backfills() {
    crate::backfill::register(READINESS_SEED_BACKFILL, |pool| async move {
        readiness_summary_seed(&pool).await
    });
}

/// One backfill batch: rebuilds `shadow_readiness_summary` from the rollup tables and writes the seed
/// marker, in ONE transaction (the triggers keep it exact from then on). `Ok(1)` the batch that
/// seeded, `Ok(0)` once the marker exists. Idempotent and resumable: a crash rolls the whole
/// transaction back.
pub async fn readiness_summary_seed(pool: &SqlitePool) -> sqlx::Result<u64> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let marked =
        sqlx::query("INSERT OR IGNORE INTO shadow_readiness_seed (id, seeded_at) VALUES (1, ?)")
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if marked == 0 {
        return Ok(0);
    }
    sqlx::query("DELETE FROM shadow_readiness_summary")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO shadow_readiness_summary
             (project_id, action_class, day_rows, total, withheld_total, would_pend, reviewed_pend)
         SELECT project_id, action_class, COUNT(*), SUM(total), SUM(would_pend + would_deny),
                SUM(would_pend), SUM(reviewed_pend)
         FROM shadow_decision_days
         WHERE mode = 'shadow'
         GROUP BY project_id, action_class",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO shadow_readiness_summary (project_id, action_class, kept_reviewed, kept_disagreed)
         SELECT project_id, action_class, COUNT(*), SUM(disagreed)
         FROM shadow_reviewed_actions
         GROUP BY project_id, action_class
         ON CONFLICT (project_id, action_class) DO UPDATE SET
             kept_reviewed = excluded.kept_reviewed, kept_disagreed = excluded.kept_disagreed",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(1)
}

/// One summary row: `(project_id, action_class, day_rows, total, withheld_total, would_pend,
/// reviewed_pend, kept_reviewed, kept_disagreed)`.
type SummaryRow = (String, String, i64, i64, i64, i64, i64, i64, i64);

/// `shadow_readiness` from the maintained summary plus the live rows. Same result as
/// [`shadow_readiness_full`]: per class, counts are summary + live; distinct reviewed actions are
/// the kept ones (summary) plus the live ones NOT already kept, and a live disagreement about an
/// action kept as agreed flips it (one point lookup per live reviewed action).
async fn shadow_readiness_incremental(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, (i64, i64, i64)>> {
    use std::collections::HashMap;

    #[derive(Default)]
    struct Acc {
        total: i64,
        withheld_total: i64,
        would_pend: i64,
        reviewed_pend: i64,
        reviewed: i64,
        disagreed: i64,
    }
    let mut classes: HashMap<(String, String), Acc> = HashMap::new();

    // The rollup half. Only classes with a rollup row count as classes; a summary row holding just
    // kept reviewed actions (`day_rows = 0`) contributes to a class only if live rows create it.
<<<<<<< HEAD
    type SummaryRow = (String, String, i64, i64, i64, i64, i64, i64, i64);
=======
>>>>>>> master
    let summary: Vec<SummaryRow> = sqlx::query_as(
        "SELECT project_id, action_class, day_rows, total, withheld_total, would_pend,
                reviewed_pend, kept_reviewed, kept_disagreed
         FROM shadow_readiness_summary",
    )
    .fetch_all(pool)
    .await?;
    let mut has_days: std::collections::HashSet<(String, String)> = Default::default();
    for (project, class, day_rows, total, withheld, pend, rpend, kept, kept_dis) in summary {
        if day_rows > 0 {
            has_days.insert((project.clone(), class.clone()));
        }
        let acc = classes.entry((project, class)).or_default();
        acc.total += total;
        acc.withheld_total += withheld;
        acc.would_pend += pend;
        acc.reviewed_pend += rpend;
        acc.reviewed += kept;
        acc.disagreed += kept_dis;
    }

    // The live half: the same grouping the full query runs on `shadow_decisions`.
    let live_rows: Vec<(String, String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT runs.project_id, shadow_decisions.action_class, COUNT(*),
                SUM(CASE WHEN shadow_decisions.decision IN ('pending_approval', 'deny')
                         THEN 1 ELSE 0 END),
                SUM(CASE WHEN shadow_decisions.decision = 'pending_approval' THEN 1 ELSE 0 END),
                SUM(CASE WHEN shadow_decisions.human_verdict IS NOT NULL
                          AND shadow_decisions.decision = 'pending_approval' THEN 1 ELSE 0 END)
         FROM shadow_decisions
         JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE runs.mode = 'shadow'
         GROUP BY runs.project_id, shadow_decisions.action_class",
    )
    .fetch_all(pool)
    .await?;
    for (project, class, total, withheld, pend, rpend) in live_rows {
        has_days.insert((project.clone(), class.clone()));
        let acc = classes.entry((project, class)).or_default();
        acc.total += total;
        acc.withheld_total += withheld;
        acc.would_pend += pend;
        acc.reviewed_pend += rpend;
    }

    // Live reviewed actions, hashed and de-duplicated by hash exactly as the full path does.
    let live: Vec<ReviewedActionRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT runs.project_id, shadow_decisions.action_class, shadow_decisions.tool_name,
                COALESCE(shadow_decisions.tool_input, ''),
                MAX(CASE WHEN ({AGREE_CASE}) = 0 THEN 1 ELSE 0 END)
         FROM shadow_decisions
         JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE runs.mode = 'shadow' AND shadow_decisions.human_verdict IS NOT NULL
         GROUP BY runs.project_id, shadow_decisions.action_class, shadow_decisions.tool_name,
                  COALESCE(shadow_decisions.tool_input, '')"
    )))
    .fetch_all(pool)
    .await?;
    let mut live_actions: HashMap<(String, String, String), bool> = HashMap::new();
    for (project, class, name, input, disagreed) in live {
        *live_actions
            .entry((project, class, action_hash(&name, &input)))
            .or_insert(false) |= disagreed != 0;
    }
    for ((project, class, hash), disagreed) in live_actions {
        let kept: Option<i64> = sqlx::query_scalar(
            "SELECT disagreed FROM shadow_reviewed_actions
             WHERE project_id = ? AND action_class = ? AND action_hash = ?",
        )
        .bind(&project)
        .bind(&class)
        .bind(&hash)
        .fetch_optional(pool)
        .await?;
        let acc = classes.entry((project, class)).or_default();
        match kept {
            None => {
                acc.reviewed += 1;
                acc.disagreed += i64::from(disagreed);
            }
            Some(0) if disagreed => acc.disagreed += 1,
            Some(_) => {}
        }
    }

    let mut rows: Vec<ClassRow> = Vec::new();
    let mut counts: HashMap<(String, String), (i64, i64)> = HashMap::new();
    for ((project, class), acc) in classes {
        if !has_days.contains(&(project.clone(), class.clone())) {
            continue;
        }
        let withheld = i64::from(acc.withheld_total == acc.total);
        rows.push((
            project.clone(),
            class.clone(),
            withheld,
            0,
            acc.would_pend,
            acc.reviewed_pend,
        ));
        counts.insert(
            (project, class),
            (acc.reviewed, acc.reviewed - acc.disagreed),
        );
    }
    Ok(assemble_readiness(rows, &counts))
}

/// `shadow_readiness` for one project, used by the promotion nudge to spot the bar being crossed.
pub async fn project_readiness(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<(i64, i64, i64)> {
    Ok(shadow_readiness(pool)
        .await?
        .remove(project_id)
        .unwrap_or((0, 0, 0)))
}

/// The project a shadow decision belongs to, or `None` when the decision id is unknown.
pub async fn project_of_decision(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT runs.project_id
         FROM shadow_decisions
         JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE shadow_decisions.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::classifier::Decision;
    use crate::governance::classifier::{CLASSIFIER_VERSION, Classification};
    use serde_json::json;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn insert_run(pool: &sqlx::SqlitePool, project_id: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, created_at)
             VALUES (?, 'test', 'running', '2026-07-18T00:00:00Z')",
        )
        .bind(project_id)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn insert_run_with_mode(pool: &sqlx::SqlitePool, project_id: &str, mode: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES (?, 'test', 'running', ?, '2026-07-18T00:00:00Z')",
        )
        .bind(project_id)
        .bind(mode)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// A DISTINCT action each time, since readiness counts distinct actions rather than rows.
    async fn insert_shadow(
        pool: &sqlx::SqlitePool,
        run_id: i64,
        action_class: &str,
        decision: &str,
        verdict: Option<&str>,
    ) -> i64 {
        static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        insert_shadow_with_input(
            pool,
            run_id,
            action_class,
            decision,
            verdict,
            &format!(r#"{{"command":"cmd-{unique}"}}"#),
        )
        .await
    }

    async fn insert_shadow_with_input(
        pool: &sqlx::SqlitePool,
        run_id: i64,
        action_class: &str,
        decision: &str,
        verdict: Option<&str>,
        tool_input: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO shadow_decisions
             (run_id, tool_name, tool_input, decision, reason, action_class,
              classifier_version, human_verdict, reviewed_at, created_at)
             VALUES (?, 'Bash', ?, ?, 'test reason', ?, ?, ?,
                     CASE WHEN ? IS NULL THEN NULL ELSE '2026-07-18T01:00:00Z' END,
                     '2026-07-18T00:00:00Z')",
        )
        .bind(run_id)
        .bind(tool_input)
        .bind(decision)
        .bind(action_class)
        .bind(CLASSIFIER_VERSION as i64)
        .bind(verdict)
        .bind(verdict)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn classification(decision: &str, action_class: &'static str) -> Classification {
        Classification {
            decision: Decision {
                decision: decision.to_owned(),
                reason: "classified reason".to_owned(),
            },
            action_class,
            reason: "classified reason".to_owned(),
            culprit: None,
            segments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn record_decision_persists_reviewable_classifier_snapshot() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let tool_input = json!({"command": "cargo test", "nested": {"full": true}});

        let id = record_decision(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &classification("allow", "read-local"),
            "0123456789abcdef",
        )
        .await
        .unwrap();

        let row: ShadowDecision = sqlx::query_as("SELECT * FROM shadow_decisions WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.run_id, run_id);
        assert_eq!(row.tool_name, "Bash");
        assert_eq!(
            row.tool_input.as_deref(),
            Some(tool_input.to_string().as_str())
        );
        assert_eq!(row.decision, "allow");
        assert_eq!(row.reason.as_deref(), Some("classified reason"));
        assert_eq!(row.action_class, "read-local");
        assert_eq!(row.classifier_version, CLASSIFIER_VERSION as i64);
        // Both identifiers: the version is the CODE, the digest the configuration a person edits.
        assert_eq!(row.policy_digest.as_deref(), Some("0123456789abcdef"));
        assert_eq!(row.human_verdict, None);
        assert_eq!(row.reviewed_at, None);
        chrono::DateTime::parse_from_rfc3339(&row.created_at).unwrap();
        // Nothing to join yet — `PostToolUse` has not fired for this call.
        assert_eq!(row.outcome, None);
        assert_eq!(row.outcome_at, None);
        assert_eq!(row.outcome_event, None);
    }

    /// Secrets are redacted before storing, a huge response is cut with a marker, the input stays
    /// JSON the judge can parse back, and the outcome still lands on its own decision.
    #[tokio::test]
    async fn a_stored_decision_is_redacted_and_capped() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let token = format!("ghp_{}", "a".repeat(36));
        let tool_input =
            json!({"command": format!("export GITHUB_TOKEN=\"ghsecret1\"; echo {token}")});

        let id = record_decision(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &classification("allow", "read-local"),
            "digest",
        )
        .await
        .unwrap();
        let tool_response = json!({
            "stdout": format!("{token}\n{}", "x".repeat(STORED_TEXT_CHARS * 4)),
            "exit_code": 0
        });
        record_outcome(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &tool_response,
            "PostToolUse",
        )
        .await
        .unwrap();

        let row: ShadowDecision = sqlx::query_as("SELECT * FROM shadow_decisions WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let input = row.tool_input.expect("the input is stored");
        assert!(!input.contains(&token), "{input}");
        assert!(!input.contains("ghsecret1"), "{input}");
        serde_json::from_str::<Value>(&input).expect("the stored input is still JSON");

        let outcome = row.outcome.expect("the outcome landed on its own decision");
        assert!(!outcome.contains(&token), "{outcome}");
        assert!(
            outcome.chars().count() <= STORED_TEXT_CHARS,
            "{}",
            outcome.len()
        );
        assert!(outcome.contains("[...]"), "a cut is marked");
    }

    /// One `Bash` call, its decision AND its outcome, on the same row.
    #[tokio::test]
    async fn record_outcome_joins_a_bash_calls_decision_and_result() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let tool_input = json!({"command": "git push origin main"});

        let id = record_decision(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &classification("allow", "push-merge-deploy"),
            "digest",
        )
        .await
        .unwrap();

        let tool_response = json!({"success": true, "exit_code": 0});
        record_outcome(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &tool_response,
            "PostToolUse",
        )
        .await
        .unwrap();

        let row: ShadowDecision = sqlx::query_as("SELECT * FROM shadow_decisions WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        // The decision half, untouched by recording the outcome.
        assert_eq!(row.decision, "allow");
        // The outcome half, now filled in.
        assert_eq!(
            row.outcome.as_deref(),
            Some(tool_response.to_string().as_str())
        );
        assert_eq!(row.outcome_event.as_deref(), Some("PostToolUse"));
        chrono::DateTime::parse_from_rfc3339(row.outcome_at.as_deref().unwrap()).unwrap();
    }

    /// Two pending decisions for the identical `(tool_name, tool_input)`: outcomes arrive in
    /// decision order, so the first outcome belongs to the first decision.
    #[tokio::test]
    async fn record_outcome_matches_the_oldest_unfilled_decision_of_two_identical_ones() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let tool_input = json!({"command": "git push origin main"});

        let first_id = record_decision(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &classification("allow", "push-merge-deploy"),
            "digest",
        )
        .await
        .unwrap();
        let second_id = record_decision(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &classification("allow", "push-merge-deploy"),
            "digest",
        )
        .await
        .unwrap();

        let first_response = json!({"success": true, "exit_code": 0});
        record_outcome(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &first_response,
            "PostToolUse",
        )
        .await
        .unwrap();

        let second_response = json!({"success": false, "exit_code": 1});
        record_outcome(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &second_response,
            "PostToolUseFailure",
        )
        .await
        .unwrap();

        let first: ShadowDecision = sqlx::query_as("SELECT * FROM shadow_decisions WHERE id = ?")
            .bind(first_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let second: ShadowDecision = sqlx::query_as("SELECT * FROM shadow_decisions WHERE id = ?")
            .bind(second_id)
            .fetch_one(&pool)
            .await
            .unwrap();

        // The first decision taken gets the first outcome to arrive, not the second.
        assert_eq!(
            first.outcome.as_deref(),
            Some(first_response.to_string().as_str())
        );
        assert_eq!(first.outcome_event.as_deref(), Some("PostToolUse"));
        // The second decision taken gets the second outcome, on its own row.
        assert_eq!(
            second.outcome.as_deref(),
            Some(second_response.to_string().as_str())
        );
        assert_eq!(second.outcome_event.as_deref(), Some("PostToolUseFailure"));
    }

    /// A `real`-mode run has no `shadow_decisions` row, so its outcome must record nothing: not
    /// fail, and not create a row `list_unreviewed`/`scoreboard` would mistake for a decision.
    #[tokio::test]
    async fn an_outcome_with_no_matching_decision_records_nothing_and_does_not_fail() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let tool_input = json!({"command": "git push origin main"});

        record_outcome(
            &pool,
            run_id,
            "Bash",
            &tool_input,
            &json!({"success": true}),
            "PostToolUse",
        )
        .await
        .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shadow_decisions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "no decision row existed, so none must be invented"
        );
    }

    #[tokio::test]
    async fn scoreboard_is_project_scoped_and_counts_would_decisions_by_class() {
        let pool = test_pool().await;
        let run_a = insert_run(&pool, "project-a").await;
        let run_b = insert_run(&pool, "project-b").await;
        insert_shadow(&pool, run_a, "read-local", "allow", None).await;
        insert_shadow(&pool, run_a, "read-local", "pending_approval", None).await;
        insert_shadow(&pool, run_a, "destructive", "deny", None).await;
        insert_shadow(&pool, run_b, "read-local", "deny", Some("reject")).await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        assert_eq!(
            tallies,
            vec![
                ClassTally {
                    mode: "real".to_owned(),
                    action_class: "destructive".to_owned(),
                    total: 1,
                    would_allow: 0,
                    would_pend: 0,
                    would_deny: 1,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 1,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
                ClassTally {
                    mode: "real".to_owned(),
                    action_class: "read-local".to_owned(),
                    total: 2,
                    would_allow: 1,
                    would_pend: 1,
                    would_deny: 0,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 2,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
            ]
        );
    }

    #[tokio::test]
    async fn scoreboard_splits_tallies_by_run_mode() {
        let pool = test_pool().await;
        let shadow_run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        let worktree_run = insert_run_with_mode(&pool, "project-a", "worktree").await;
        insert_shadow(&pool, shadow_run, "read-local", "allow", None).await;
        insert_shadow(
            &pool,
            shadow_run,
            "push-merge-deploy",
            "pending_approval",
            None,
        )
        .await;
        insert_shadow(&pool, worktree_run, "read-local", "allow", None).await;
        insert_shadow(
            &pool,
            worktree_run,
            "push-merge-deploy",
            "pending_approval",
            None,
        )
        .await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        assert_eq!(
            tallies,
            vec![
                ClassTally {
                    mode: "shadow".to_owned(),
                    action_class: "push-merge-deploy".to_owned(),
                    total: 1,
                    would_allow: 0,
                    would_pend: 1,
                    would_deny: 0,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 1,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
                ClassTally {
                    mode: "shadow".to_owned(),
                    action_class: "read-local".to_owned(),
                    total: 1,
                    would_allow: 1,
                    would_pend: 0,
                    would_deny: 0,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 1,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
                ClassTally {
                    mode: "worktree".to_owned(),
                    action_class: "push-merge-deploy".to_owned(),
                    total: 1,
                    would_allow: 0,
                    would_pend: 1,
                    would_deny: 0,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 1,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
                ClassTally {
                    mode: "worktree".to_owned(),
                    action_class: "read-local".to_owned(),
                    total: 1,
                    would_allow: 1,
                    would_pend: 0,
                    would_deny: 0,
                    reviewed: 0,
                    agree: 0,
                    disagree: 0,
                    stricter: 0,
                    looser: 0,
                    unreviewed: 1,
                    oldest_unreviewed_at: Some("2026-07-18T00:00:00Z".to_owned()),
                    reviewed_allow: 0,
                    reviewed_pend: 0,
                    reviewed_deny: 0,
                },
            ]
        );
    }

    #[tokio::test]
    async fn scoreboard_counts_human_agreement_and_disagreement() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        insert_shadow(&pool, run_id, "governance", "allow", Some("approve")).await;
        insert_shadow(
            &pool,
            run_id,
            "governance",
            "pending_approval",
            Some("reject"),
        )
        .await;
        insert_shadow(&pool, run_id, "governance", "deny", Some("approve")).await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        assert_eq!(tallies[0].mode, "real");
        assert_eq!(tallies[0].reviewed, 3);
        assert_eq!(tallies[0].agree, 2);
        assert_eq!(tallies[0].disagree, 1);
    }

    async fn set_created_at(pool: &sqlx::SqlitePool, id: i64, created_at: &str) {
        sqlx::query("UPDATE shadow_decisions SET created_at = ? WHERE id = ?")
            .bind(created_at)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn scoreboard_stricter_plus_looser_equals_disagree() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        insert_shadow(&pool, run_id, "governance", "allow", Some("reject")).await;
        insert_shadow(&pool, run_id, "governance", "deny", Some("approve")).await;
        insert_shadow(
            &pool,
            run_id,
            "governance",
            "pending_approval",
            Some("approve"),
        )
        .await;
        insert_shadow(&pool, run_id, "governance", "allow", Some("approve")).await;
        insert_shadow(&pool, run_id, "governance", "deny", Some("reject")).await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        assert_eq!(tallies[0].disagree, 3);
        assert_eq!(tallies[0].stricter, 1, "reject of an allow is stricter");
        assert_eq!(tallies[0].looser, 2, "approve of a deny/pend is looser");
        assert_eq!(tallies[0].stricter + tallies[0].looser, tallies[0].disagree);
    }

    #[tokio::test]
    async fn scoreboard_reports_unreviewed_oldest_and_reviewed_by_decision() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let newer = insert_shadow(&pool, run_id, "governance", "pending_approval", None).await;
        let older = insert_shadow(&pool, run_id, "governance", "allow", None).await;
        set_created_at(&pool, newer, "2026-07-20T00:00:00Z").await;
        set_created_at(&pool, older, "2026-07-10T00:00:00Z").await;
        insert_shadow(&pool, run_id, "governance", "allow", Some("approve")).await;
        insert_shadow(&pool, run_id, "governance", "allow", Some("reject")).await;
        insert_shadow(
            &pool,
            run_id,
            "governance",
            "pending_approval",
            Some("approve"),
        )
        .await;
        insert_shadow(&pool, run_id, "governance", "deny", Some("reject")).await;
        insert_shadow(&pool, run_id, "read-local", "allow", Some("approve")).await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        let gov = tallies
            .iter()
            .find(|t| t.action_class == "governance")
            .unwrap();
        assert_eq!(gov.unreviewed, 2);
        assert_eq!(
            gov.oldest_unreviewed_at.as_deref(),
            Some("2026-07-10T00:00:00Z")
        );
        assert_eq!(gov.reviewed_allow, 2);
        assert_eq!(gov.reviewed_pend, 1);
        assert_eq!(gov.reviewed_deny, 1);
        let other = tallies
            .iter()
            .find(|t| t.action_class == "read-local")
            .unwrap();
        assert_eq!(other.unreviewed, 0);
        assert_eq!(other.oldest_unreviewed_at, None);
    }

    #[tokio::test]
    async fn a_mixed_class_is_not_ready_with_no_withheld_decision_reviewed() {
        let pool = test_pool().await;
        let run_id = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run_id, "governance", "allow", Some("approve")).await;
        }
        for _ in 0..3 {
            insert_shadow(&pool, run_id, "governance", "pending_approval", None).await;
        }

        let tallies = scoreboard(&pool, "project-a").await.unwrap();
        let t = &tallies[0];
        let readiness = shadow_readiness(&pool).await.unwrap();
        let (ready, total, _withheld) = readiness.get("project-a").copied().unwrap();

        assert!(
            class_ready(t.reviewed, t.agree),
            "the allows alone must clear the bar, or this test no longer isolates the withheld rule"
        );
        assert_eq!(
            (ready, total),
            (0, 1),
            "agreement on allows alone must not make a class with unreviewed withholds ready"
        );
        assert_eq!(t.reviewed_pend, 0, "no withheld decision was reviewed");
        assert!(t.would_pend > 0);
    }

    #[tokio::test]
    async fn scoreboard_keeps_worktree_in_its_own_row_for_the_new_fields() {
        let pool = test_pool().await;
        let shadow_run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        let worktree_run = insert_run_with_mode(&pool, "project-a", "worktree").await;
        let pending = insert_shadow(&pool, shadow_run, "governance", "allow", None).await;
        set_created_at(&pool, pending, "2026-07-10T00:00:00Z").await;
        insert_shadow(&pool, worktree_run, "governance", "allow", Some("reject")).await;
        insert_shadow(&pool, worktree_run, "governance", "deny", Some("approve")).await;

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        assert_eq!(tallies.len(), 2);
        let (s, w) = (&tallies[0], &tallies[1]);
        assert_eq!((s.mode.as_str(), w.mode.as_str()), ("shadow", "worktree"));
        assert_eq!(s.unreviewed, 1);
        assert_eq!(
            s.oldest_unreviewed_at.as_deref(),
            Some("2026-07-10T00:00:00Z")
        );
        assert_eq!((s.stricter, s.looser, s.reviewed_allow), (0, 0, 0));
        assert_eq!(w.unreviewed, 0);
        assert_eq!(w.oldest_unreviewed_at, None);
        assert_eq!((w.stricter, w.looser), (1, 1));
        assert_eq!(
            (w.reviewed_allow, w.reviewed_pend, w.reviewed_deny),
            (1, 0, 1)
        );
    }

    #[tokio::test]
    async fn scoreboard_new_fields_do_not_change_existing_counts_or_the_95_percent_edge() {
        let pool = test_pool().await;
        let run_id = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for i in 0..20 {
            let a = if i < 1 { "reject" } else { "approve" };
            let b = if i < 2 { "reject" } else { "approve" };
            insert_shadow(&pool, run_id, "edge-a", "allow", Some(a)).await;
            insert_shadow(&pool, run_id, "edge-b", "allow", Some(b)).await;
        }

        let tallies = scoreboard(&pool, "project-a").await.unwrap();

        let (a, b) = (&tallies[0], &tallies[1]);
        assert_eq!(
            (a.total, a.would_allow, a.would_pend, a.would_deny),
            (20, 20, 0, 0)
        );
        assert_eq!((a.reviewed, a.agree, a.disagree), (20, 19, 1));
        assert_eq!((b.reviewed, b.agree, b.disagree), (20, 18, 2));
        assert!(class_ready(20, 19));
        assert!(!class_ready(20, 18));
        assert!(class_ready(a.reviewed, a.agree));
        assert!(!class_ready(b.reviewed, b.agree));
        let readiness = shadow_readiness(&pool).await.unwrap();
        assert_eq!(readiness.get("project-a").copied(), Some((1, 2, 0)));
    }

    #[tokio::test]
    async fn list_unreviewed_returns_only_null_verdicts_for_project() {
        let pool = test_pool().await;
        let run_a = insert_run_with_mode(&pool, "project-a", "shadow").await;
        let run_b = insert_run_with_mode(&pool, "project-b", "shadow").await;
        let expected = insert_shadow(&pool, run_a, "read-local", "allow", None).await;
        insert_shadow(&pool, run_a, "destructive", "deny", Some("reject")).await;
        insert_shadow(&pool, run_b, "read-local", "allow", None).await;

        let decisions = list_unreviewed(&pool, "project-a").await.unwrap();

        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].id, expected);
        assert_eq!(decisions[0].human_verdict, None);
    }

    /// `list_unreviewed` shows unreviewed decisions from `shadow`-mode runs only, never `worktree`.
    #[tokio::test]
    async fn the_review_list_only_shows_what_counts_towards_promotion() {
        let pool = test_pool().await;
        let shadow_run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        let worktree_run = insert_run_with_mode(&pool, "project-a", "worktree").await;
        let expected = insert_shadow(&pool, shadow_run, "read-local", "allow", None).await;
        insert_shadow(&pool, worktree_run, "read-local", "allow", None).await;

        let decisions = list_unreviewed(&pool, "project-a").await.unwrap();

        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].id, expected);
    }

    #[tokio::test]
    async fn set_verdict_removes_unreviewed_and_updates_scoreboard() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let id = insert_shadow(&pool, run_id, "read-local", "allow", None).await;

        set_verdict(&pool, id, "approve").await.unwrap();

        assert!(
            list_unreviewed(&pool, "project-a")
                .await
                .unwrap()
                .is_empty()
        );
        let row: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT human_verdict, reviewed_at FROM shadow_decisions WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0.as_deref(), Some("approve"));
        chrono::DateTime::parse_from_rfc3339(row.1.as_deref().unwrap()).unwrap();
        let tally = &scoreboard(&pool, "project-a").await.unwrap()[0];
        assert_eq!(tally.mode, "real");
        assert_eq!((tally.reviewed, tally.agree, tally.disagree), (1, 1, 0));
    }

    #[tokio::test]
    async fn a_verdict_is_recorded_once_and_a_replay_leaves_it_alone() {
        let pool = test_pool().await;
        let run_id = insert_run(&pool, "project-a").await;
        let id = insert_shadow(&pool, run_id, "read-local", "allow", None).await;

        assert!(set_verdict(&pool, id, "approve").await.unwrap());
        let first: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT human_verdict, reviewed_at FROM shadow_decisions WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();

        // A replay must change nothing AND report so: `post_shadow_verdict` turns `Ok(false)` into 404.
        assert!(!set_verdict(&pool, id, "reject").await.unwrap());
        let after: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT human_verdict, reviewed_at FROM shadow_decisions WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after, first);
        assert_eq!(after.0.as_deref(), Some("approve"));

        // An unknown id is also `false`.
        assert!(!set_verdict(&pool, id + 999, "approve").await.unwrap());
    }

    #[test]
    fn class_ready_needs_both_enough_reviews_and_enough_agreement() {
        // Under the review floor, however perfect the agreement.
        assert!(!class_ready(9, 9));
        // Exactly at the floor, unanimous.
        assert!(class_ready(10, 10));
        // Exactly at the rate: 19/20 is 95%.
        assert!(class_ready(20, 19));
        // Just under: 18/20 is 90%.
        assert!(!class_ready(20, 18));
        // No reviews at all is not "vacuously perfect".
        assert!(!class_ready(0, 0));
    }

    #[test]
    fn promotable_requires_evidence_not_just_the_absence_of_failure() {
        // A project that has never exercised a class has not earned anything.
        assert!(!promotable(0, 0, 0));
        assert!(promotable(1, 1, 1));
        assert!(promotable(4, 4, 1));
        // One class still short holds the whole project.
        assert!(!promotable(3, 4, 1));
    }

    #[tokio::test]
    async fn promotable_requires_a_withheld_class_not_just_reads() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // Both exercised classes are classifier allows, and both clear the existing review bar.
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
            insert_shadow(&pool, run, "vcs-local", "allow", Some("approve")).await;
        }

        let readiness = shadow_readiness(&pool).await.unwrap();
        let (classes_ready, classes_total, withheld_classes_ready) =
            readiness.get("project-a").copied().unwrap();

        assert_eq!(
            (classes_ready, classes_total, withheld_classes_ready),
            (2, 2, 0)
        );
        assert!(!promotable(
            classes_ready,
            classes_total,
            withheld_classes_ready
        ));

        pool.close().await;
    }

    #[tokio::test]
    async fn a_class_with_two_decisions_counts_as_one_class() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // Two classifier versions leave one class with two decisions; still one exercised class.
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
            insert_shadow(&pool, run, "read-local", "pending_approval", Some("reject")).await;
        }

        let readiness = shadow_readiness(&pool).await.unwrap();
        let (classes_ready, classes_total, withheld_classes_ready) =
            readiness.get("project-a").copied().unwrap();

        assert_eq!(
            (classes_ready, classes_total, withheld_classes_ready),
            (1, 1, 0),
            "one action class must not become two readiness classes when its decision changes"
        );
        assert!(!promotable(
            classes_ready,
            classes_total,
            withheld_classes_ready
        ));

        pool.close().await;
    }

    #[tokio::test]
    async fn promotable_once_a_withheld_class_is_reviewed_and_ready() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // The same ready allow-only corpus is not enough by itself.
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
            insert_shadow(&pool, run, "vcs-local", "allow", Some("approve")).await;
        }
        // A reviewed class where the classifier withheld supplies the missing evidence.
        for _ in 0..10 {
            insert_shadow(
                &pool,
                run,
                "push-merge-deploy",
                "pending_approval",
                Some("reject"),
            )
            .await;
        }

        let readiness = shadow_readiness(&pool).await.unwrap();
        let (classes_ready, classes_total, withheld_classes_ready) =
            readiness.get("project-a").copied().unwrap();

        assert_eq!(
            (classes_ready, classes_total, withheld_classes_ready),
            (3, 3, 1)
        );
        assert!(promotable(
            classes_ready,
            classes_total,
            withheld_classes_ready
        ));

        pool.close().await;
    }

    #[tokio::test]
    async fn a_catch_all_class_is_not_evidence_of_restraint() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        for _ in 0..READINESS_MIN_REVIEWED {
            insert_shadow(
                &pool,
                run,
                "unrecognized",
                "pending_approval",
                Some("reject"),
            )
            .await;
        }

        let readiness = project_readiness(&pool, "project-a").await.unwrap();
        pool.close().await;

        assert_eq!(readiness, (1, 1, 0));
        assert!(!promotable(readiness.0, readiness.1, readiness.2));
    }

    #[tokio::test]
    async fn a_named_hazard_class_is_evidence_of_restraint() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        for _ in 0..READINESS_MIN_REVIEWED {
            insert_shadow(
                &pool,
                run,
                "push-merge-deploy",
                "pending_approval",
                Some("reject"),
            )
            .await;
        }

        let readiness = shadow_readiness(&pool)
            .await
            .unwrap()
            .get("project-a")
            .copied()
            .unwrap();
        pool.close().await;

        assert_eq!(readiness, (1, 1, 1));
        assert!(promotable(readiness.0, readiness.1, readiness.2));
    }

    #[tokio::test]
    async fn the_nucleos_data_class_is_evidence_of_restraint() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // A hard deny has no approval path: every decision of the class is a refusal.
        for _ in 0..READINESS_MIN_REVIEWED {
            insert_shadow(&pool, run, "nucleos-data", "deny", Some("reject")).await;
        }

        let readiness = shadow_readiness(&pool)
            .await
            .unwrap()
            .get("project-a")
            .copied()
            .unwrap();
        pool.close().await;

        assert_eq!(readiness, (1, 1, 1));
        assert!(promotable(readiness.0, readiness.1, readiness.2));
    }

    #[tokio::test]
    async fn an_unknown_workspace_is_not_evidence_of_restraint() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        for _ in 0..READINESS_MIN_REVIEWED {
            insert_shadow(
                &pool,
                run,
                "no-workspace",
                "pending_approval",
                Some("reject"),
            )
            .await;
        }

        let readiness = project_readiness(&pool, "project-a").await.unwrap();
        pool.close().await;

        assert_eq!(readiness, (1, 1, 0));
        assert!(!promotable(readiness.0, readiness.1, readiness.2));
    }

    #[tokio::test]
    async fn zero_exercised_classes_is_still_not_promotable() {
        let pool = test_pool().await;

        let readiness = shadow_readiness(&pool).await.unwrap();
        let (classes_ready, classes_total, withheld_classes_ready) =
            readiness.get("project-a").copied().unwrap_or((0, 0, 0));

        assert_eq!(
            (classes_ready, classes_total, withheld_classes_ready),
            (0, 0, 0)
        );
        assert!(!promotable(
            classes_ready,
            classes_total,
            withheld_classes_ready
        ));

        pool.close().await;
    }

    #[tokio::test]
    async fn shadow_readiness_counts_ready_classes_per_project() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // `read-local` clears the bar: 10 reviewed, all agreeing.
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }
        // `push-merge-deploy` is exercised but nowhere near reviewed enough.
        insert_shadow(
            &pool,
            run,
            "push-merge-deploy",
            "pending_approval",
            Some("reject"),
        )
        .await;

        let readiness = shadow_readiness(&pool).await.unwrap();

        // The only ready class is an `allow` one, so nothing withheld has been validated yet.
        assert_eq!(readiness.get("project-a").copied(), Some((1, 2, 0)));
        assert!(!promotable(1, 2, 0));
    }

    /// A class with withheld (`pending_approval`) decisions but none reviewed is not ready.
    #[tokio::test]
    async fn class_with_unreviewed_pending_approval_is_not_ready() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }
        insert_shadow(&pool, run, "read-local", "pending_approval", None).await;

        let readiness = shadow_readiness(&pool).await.unwrap();

        assert_eq!(readiness.get("project-a").copied(), Some((0, 1, 0)));
    }

    /// Symmetric guard: one reviewed, agreeing `pending_approval` decision keeps the class ready.
    #[tokio::test]
    async fn class_with_reviewed_pending_approval_stays_ready() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }
        insert_shadow(&pool, run, "read-local", "pending_approval", Some("reject")).await;

        let readiness = shadow_readiness(&pool).await.unwrap();

        // Mixed allow + pending evidence is never "withheld", so the third number stays 0.
        assert_eq!(readiness.get("project-a").copied(), Some((1, 1, 0)));
    }

    /// Symmetric guard: a class with no `pending_approval` decisions at all is unaffected.
    #[tokio::test]
    async fn class_with_only_allow_decisions_stays_ready() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }

        let readiness = shadow_readiness(&pool).await.unwrap();

        assert_eq!(readiness.get("project-a").copied(), Some((1, 1, 0)));
    }

    /// One command looped ten times and bulk-approved is one action checked, not ten.
    #[tokio::test]
    async fn repeating_one_action_does_not_earn_promotion() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        for _ in 0..10 {
            insert_shadow_with_input(
                &pool,
                run,
                "read-local",
                "allow",
                Some("approve"),
                r#"{"command":"ls"}"#,
            )
            .await;
        }

        let readiness = shadow_readiness(&pool).await.unwrap();

        assert_eq!(
            readiness.get("project-a").copied(),
            Some((0, 1, 0)),
            "one action reviewed ten times is one piece of evidence"
        );
        assert!(!promotable(0, 1, 0));
    }

    /// A disagreement about an action stands however many times it was also approved.
    #[tokio::test]
    async fn an_action_ever_rejected_never_counts_as_agreement() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;

        // Nine distinct actions the human agreed with.
        for _ in 0..9 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }
        // A tenth action, rejected once and approved once — the classifier called it `allow`.
        let contested = r#"{"command":"curl http://evil.test"}"#;
        insert_shadow_with_input(&pool, run, "read-local", "allow", Some("reject"), contested)
            .await;
        insert_shadow_with_input(
            &pool,
            run,
            "read-local",
            "allow",
            Some("approve"),
            contested,
        )
        .await;

        let readiness = shadow_readiness(&pool).await.unwrap();

        // 10 distinct actions reviewed, 9 agreed = 90%, under the 95% bar.
        assert_eq!(readiness.get("project-a").copied(), Some((0, 1, 0)));
    }

    /// Rows with a NULL `policy_digest` keep counting toward review and agreement: the reader counts
    /// distinct digests rather than grouping by them, which would orphan those rows.
    #[tokio::test]
    async fn rows_with_no_digest_still_count_toward_promotion() {
        let pool = test_pool().await;
        let run = insert_run_with_mode(&pool, "project-a", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run, "read-local", "allow", Some("approve")).await;
        }

        assert_eq!(
            shadow_readiness(&pool)
                .await
                .unwrap()
                .get("project-a")
                .copied(),
            Some((1, 1, 0)),
            "a class whose evidence predates the column must still be able to become ready"
        );
    }

    #[tokio::test]
    async fn shadow_readiness_ignores_non_shadow_runs() {
        let pool = test_pool().await;
        let worktree_run = insert_run_with_mode(&pool, "project-a", "worktree").await;
        for _ in 0..10 {
            insert_shadow(&pool, worktree_run, "read-local", "allow", Some("approve")).await;
        }

        // An enforced worktree decision must not count toward the bar.
        assert_eq!(
            shadow_readiness(&pool).await.unwrap().get("project-a"),
            None
        );
        assert_eq!(
            project_readiness(&pool, "project-a").await.unwrap(),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn project_readiness_scopes_to_one_project() {
        let pool = test_pool().await;
        let run_a = insert_run_with_mode(&pool, "project-a", "shadow").await;
        let run_b = insert_run_with_mode(&pool, "project-b", "shadow").await;
        for _ in 0..10 {
            insert_shadow(&pool, run_a, "read-local", "allow", Some("approve")).await;
        }
        insert_shadow(&pool, run_b, "read-local", "allow", None).await;

        assert_eq!(
            project_readiness(&pool, "project-a").await.unwrap(),
            (1, 1, 0)
        );
        assert_eq!(
            project_readiness(&pool, "project-b").await.unwrap(),
            (0, 1, 0)
        );
        assert_eq!(
            project_readiness(&pool, "project-c").await.unwrap(),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn project_of_decision_resolves_through_the_run() {
        let pool = test_pool().await;
        let run = insert_run(&pool, "project-a").await;
        let id = insert_shadow(&pool, run, "read-local", "allow", None).await;

        assert_eq!(
            project_of_decision(&pool, id).await.unwrap().as_deref(),
            Some("project-a")
        );
        assert_eq!(project_of_decision(&pool, id + 999).await.unwrap(), None);
    }

    /// Fills a mix of live and old (prunable) decisions for readiness equivalence checks.
    async fn readiness_fixture(pool: &sqlx::SqlitePool) {
        let p = insert_run_with_mode(pool, "p", "shadow").await;
        let q = insert_run_with_mode(pool, "q", "shadow").await;
        let wt = insert_run_with_mode(pool, "p", "worktree").await;
        let mut old = Vec::new();
        for _ in 0..12 {
            old.push(insert_shadow(pool, p, "net", "allow", Some("approve")).await);
        }
        for _ in 0..11 {
            old.push(
                insert_shadow(pool, p, "destructive", "pending_approval", Some("reject")).await,
            );
        }
        old.push(insert_shadow(pool, p, "destructive", "pending_approval", Some("approve")).await);
        // The same action three times: one distinct action, however often it ran.
        for _ in 0..3 {
            old.push(
                insert_shadow_with_input(pool, q, "net", "allow", Some("approve"), "dup-input")
                    .await,
            );
        }
        old.push(insert_shadow(pool, q, "net", "deny", Some("reject")).await);
        // Worktree-mode decisions never count.
        old.push(insert_shadow(pool, wt, "net", "allow", Some("approve")).await);
        for id in old {
            set_created_at(pool, id, "2026-07-18T00:00:00Z").await;
        }
        // Live rows: unreviewed, reviewed, and a class only live rows know.
        insert_shadow(pool, p, "net", "allow", None).await;
        insert_shadow(pool, p, "net", "allow", Some("approve")).await;
        insert_shadow(pool, p, "secrets", "deny", Some("reject")).await;
    }

    async fn assert_readiness_equivalent(pool: &sqlx::SqlitePool, step: &str) {
        let full = shadow_readiness_full(pool).await.unwrap();
        let incremental = shadow_readiness_incremental(pool).await.unwrap();
        assert_eq!(incremental, full, "{step}: incremental differs from full");
        assert_eq!(
            shadow_readiness(pool).await.unwrap(),
            full,
            "{step}: dispatcher differs from full"
        );
    }

    #[tokio::test]
    async fn readiness_is_unseeded_until_the_backfill_and_still_correct() {
        let pool = test_pool().await;
        readiness_fixture(&pool).await;
        assert!(!readiness_summary_seeded(&pool).await.unwrap());
        assert_eq!(
            shadow_readiness(&pool).await.unwrap(),
            shadow_readiness_full(&pool).await.unwrap()
        );
        assert_eq!(readiness_summary_seed(&pool).await.unwrap(), 1);
        assert_eq!(readiness_summary_seed(&pool).await.unwrap(), 0);
        assert!(readiness_summary_seeded(&pool).await.unwrap());
    }

    /// Same inputs, same readiness: the full computation (reference) and the summary-backed one,
    /// seeded before and after the rollup, with live rows added on either side of a prune.
    #[tokio::test]
    async fn readiness_incremental_equals_full_across_prune_and_new_rows() {
        let pool = test_pool().await;
        readiness_fixture(&pool).await;
        let before = shadow_readiness_full(&pool).await.unwrap();
        assert!(before.get("p").is_some_and(|r| r.1 > 0), "{before:?}");

        // Seeded while everything is still live: the summary is empty, live rows carry it all.
        readiness_summary_seed(&pool).await.unwrap();
        assert_readiness_equivalent(&pool, "seeded before prune").await;

        // Fold the old reviewed rows into the rollup; the triggers move them into the summary.
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let pruned = rollup::prune(&pool, rollup::RAW_RETENTION_DAYS, now)
            .await
            .unwrap();
        assert!(pruned.rows > 0, "{pruned:?}");
        assert_readiness_equivalent(&pool, "after prune").await;
        assert_eq!(shadow_readiness(&pool).await.unwrap(), before);

        // A live row about an action already kept (same input) with the opposite verdict, plus
        // fresh classes and a second project.
        let p = insert_run_with_mode(&pool, "p", "shadow").await;
        let r = insert_run_with_mode(&pool, "r", "shadow").await;
        insert_shadow_with_input(&pool, p, "net", "allow", Some("reject"), "dup-input").await;
        let q = insert_run_with_mode(&pool, "q", "shadow").await;
        insert_shadow_with_input(&pool, q, "net", "allow", Some("reject"), "dup-input").await;
        for _ in 0..10 {
            insert_shadow(&pool, r, "net", "pending_approval", Some("reject")).await;
        }
        assert_readiness_equivalent(&pool, "live rows after prune").await;

        // A second prune of the newly old rows folds into days that already exist.
        let live_old = insert_shadow(&pool, r, "net", "allow", Some("approve")).await;
        set_created_at(&pool, live_old, "2026-07-18T00:00:00Z").await;
        rollup::prune(&pool, rollup::RAW_RETENTION_DAYS, now)
            .await
            .unwrap();
        assert_readiness_equivalent(&pool, "second prune").await;
    }

    /// The summary survives rows written directly into the rollup tables (any writer), including
    /// the upsert that adds to an existing day and a delete.
    #[tokio::test]
    async fn readiness_summary_triggers_follow_direct_rollup_writes() {
        let pool = test_pool().await;
        readiness_summary_seed(&pool).await.unwrap();
        for (day, total) in [("2026-07-01", 5), ("2026-07-02", 7)] {
            sqlx::query(
                "INSERT INTO shadow_decision_days
                 (day, project_id, mode, action_class, policy_digest, total, would_pend,
                  reviewed_pend)
                 VALUES (?, 'p', 'shadow', 'net', '', ?, 2, 1)",
            )
            .bind(day)
            .bind(total)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE shadow_decision_days SET total = total + 3, would_deny = 1 WHERE day = '2026-07-01'")
            .execute(&pool)
            .await
            .unwrap();
        for (hash, disagreed) in [("h1", 0), ("h2", 1), ("h3", 0)] {
            sqlx::query(
                "INSERT INTO shadow_reviewed_actions (project_id, action_class, action_hash, disagreed)
                 VALUES ('p', 'net', ?, ?)",
            )
            .bind(hash)
            .bind(disagreed)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE shadow_reviewed_actions SET disagreed = 1 WHERE action_hash = 'h3'")
            .execute(&pool)
            .await
            .unwrap();
        assert_readiness_equivalent(&pool, "direct writes").await;
        sqlx::query("DELETE FROM shadow_decision_days WHERE day = '2026-07-02'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM shadow_reviewed_actions WHERE action_hash = 'h1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_readiness_equivalent(&pool, "after deletes").await;
    }

    /// Rows read outside the summary do not grow with old history: a project with a pruned history
    /// of any size is answered from one summary row plus its live rows.
    #[tokio::test]
    async fn readiness_summary_stays_one_row_per_class_however_long_the_history() {
        let pool = test_pool().await;
        readiness_summary_seed(&pool).await.unwrap();
        for day in 1..=28 {
            sqlx::query(
                "INSERT INTO shadow_decision_days
                 (day, project_id, mode, action_class, policy_digest, total)
                 VALUES (?, 'p', 'shadow', 'net', '', 4)",
            )
            .bind(format!("2026-06-{day:02}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shadow_readiness_summary")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        assert_readiness_equivalent(&pool, "long history").await;
    }
}
