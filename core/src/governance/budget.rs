//! §spec agenticos-foundation-and-autopilot

use chrono::{DateTime, Datelike, Utc};
use sqlx::SqlitePool;

pub const PAUSE_SOURCE: &str = "budget";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetPeriod {
    Daily,
    Weekly,
    Monthly,
}

impl BudgetPeriod {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }

    pub fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetConfig {
    pub limit_usd: Option<f64>,
    pub period: BudgetPeriod,
    pub hourly_limit_usd: Option<f64>,
    pub per_run_reserve_usd: f64,
    pub time_cost_per_hour_usd: f64,
}

/// Whether a paused budget will lift on its own, and roughly when.
///
/// Carried because a job is a sequence and therefore has a choice a single run never had: park and
/// resume, or stop and hand back the partial. Getting it from the reason string would work until
/// somebody reworded the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseKind {
    /// The trailing-hour brake, or a check that could not be made this time. Both reopen without
    /// anyone doing anything, so work stopped for this reason is worth coming back to.
    Transient,
    /// The budget window's own ceiling. Nothing reopens it before the period rolls over, which for
    /// the default monthly window can be weeks — far past any deadline a caller is willing to wait.
    Window,
}

/// Whether autonomy may start a new proactive run under the current budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetDecision {
    Allow,
    Pause {
        reason: String,
        kind: PauseKind,
        source: &'static str,
    },
}

/// One run's contribution to the budget, already parsed from the `runs` table.
#[derive(Debug, Clone)]
pub struct SpendRow {
    // Loaded and no longer read by the arithmetic: spend is summed run by run, and grouping by
    // session was the undercount `compute_spend` describes. Kept so a reader can still tell which
    // runs continued one conversation.
    #[allow(dead_code)]
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
    // Retained as loaded run telemetry for non-pricing readers. Without a price table these fields
    // must not influence the conservative time approximation.
    #[allow(dead_code)]
    pub input_tokens: Option<i64>,
    #[allow(dead_code)]
    pub output_tokens: Option<i64>,
    #[allow(dead_code)]
    pub cache_read_tokens: Option<i64>,
    #[allow(dead_code)]
    pub num_turns: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// When the model-request watcher was armed; `None` means unknown (see `unmeasured_usd`).
    pub model_watch: Option<String>,
    /// The first point a model request may have been in flight; `None` while none is known.
    pub model_requested_at: Option<String>,
}

/// A run with an unknown cost still consumed at least this much wall time for approximation, so a
/// zero/near-zero-duration run is never counted as $0 (spec §8.5: unmeasured cost is never free).
const MIN_APPROX_SECONDS: i64 = 60;

/// The most wall time one run is ever approximated for: four hours, so $12 at the default $3/h.
///
/// Nothing else bounds it. No run has a hard duration limit — the runners' timeouts are silence
/// timeouts, and an assistant turn whose CLI hangs stays `running` until somebody cancels it or the
/// daemon restarts — so without a ceiling the approximation grows with the clock and stops meaning
/// anything. Run 900677, a browser-panel turn that never reported a result, sat open for 44.6 hours
/// and was billed $133.71 on the Analytics page for it. Four hours because the longest run in the
/// house database that reported its own usage while doing work ran 2.7 hours, and the largest cost
/// any run ever reported is $11.57: the cap still covers the most expensive run ever measured, and
/// past it the elapsed time says the run was forgotten, not that it was spending.
const MAX_APPROX_SECONDS: i64 = 4 * 60 * 60;

/// PURE: what a run that lasted `created_at`..`end` is assumed to have cost at `rate_per_hour`.
///
/// Public because the same approximation is written durably at termination (`runs.rs`) for a run
/// that ended without reporting a cost. Two implementations of one number would drift, and the drift
/// would show up as a total that moves the moment a stored value lands. The same function is what
/// the Analytics page prices with (`analytics/sessions.rs`), for the same reason.
///
/// Floored at `MIN_APPROX_SECONDS` and capped at `MAX_APPROX_SECONDS`.
pub fn time_approx_usd(created_at: DateTime<Utc>, end: DateTime<Utc>, rate_per_hour: f64) -> f64 {
    let elapsed_seconds = (end - created_at).num_seconds();
    let seconds = elapsed_seconds.clamp(MIN_APPROX_SECONDS, MAX_APPROX_SECONDS);
    (seconds as f64 / 3600.0) * rate_per_hour
}

/// PURE: what a run that reported no cost is priced at. `time_approx_usd`, except that $0 is
/// allowed when we MEASURED that no model request was sent (spec §8.5, decision of 2026-07-20:
/// an unmeasured cost is never free).
///
/// - `model_watch` NULL: the watcher was never armed, so nothing is known; the estimate, as before.
/// - armed and a request marked: the estimate.
/// - armed, no request, `terminal`: nothing was ever sent, so 0.
/// - armed, no request, still open: the estimate, because the marker write may lag the request.
///   A late marker also flips an ended run back to the estimate, since this is recomputed on read.
pub fn unmeasured_usd(
    created_at: DateTime<Utc>,
    end: DateTime<Utc>,
    model_watch: Option<&str>,
    model_requested_at: Option<&str>,
    terminal: bool,
    rate_per_hour: f64,
) -> f64 {
    if model_watch.is_some() && model_requested_at.is_none() && terminal {
        return 0.0;
    }
    time_approx_usd(created_at, end, rate_per_hour)
}

fn time_approx(row: &SpendRow, now: DateTime<Utc>, rate_per_hour: f64) -> f64 {
    unmeasured_usd(
        row.created_at,
        row.completed_at.unwrap_or(now),
        row.model_watch.as_deref(),
        row.model_requested_at.as_deref(),
        row.completed_at.is_some(),
        rate_per_hour,
    )
}

/// Total spend across `rows`: each run for the cost it reported, and a run that reported none for
/// the time it ran. `now` is used for the duration of rows that have not completed yet.
///
/// **Run by run, and never one figure per session.** This used to count the largest cost in each
/// session, on the belief that `--resume` reports the cumulative session total. It reports its own
/// invocation, and the database had been saying so: the assistant's session `e38f60a4` is thirteen
/// resumed turns with a cost each, running 0.084, 0.207, 0.309, 0.043 — no running total goes down —
/// and approval resume 900475 reported 5 turns and $0.12 for a session that had taken 31. Counting
/// the largest billed that conversation 0.309 of the 1.49 it reported, and billed every run an
/// approval split for the part after the approval, while the budget believed it was rounding up.
///
/// Summing keeps what the maximum was defending: a later, smaller report can no longer erase spend
/// already counted, because nothing is ever replaced.
pub fn compute_spend(rows: &[SpendRow], now: DateTime<Utc>, cfg: &BudgetConfig) -> f64 {
    let rate = cfg.time_cost_per_hour_usd;
    rows.iter()
        .map(|row| row.cost_usd.unwrap_or_else(|| time_approx(row, now, rate)))
        .sum()
}

pub async fn load_budget_config(pool: &SqlitePool) -> sqlx::Result<BudgetConfig> {
    let row: (Option<f64>, String, Option<f64>, f64, f64) = sqlx::query_as(
        "SELECT budget_limit_usd, budget_period, budget_hourly_limit_usd,
                budget_per_run_reserve_usd, budget_time_cost_per_hour_usd
         FROM autopilot_global LIMIT 1",
    )
    .fetch_one(pool)
    .await?;
    let period = BudgetPeriod::from_db_str(&row.1).ok_or_else(|| {
        sqlx::Error::Protocol(format!("invalid budget period in database: {}", row.1))
    })?;
    Ok(BudgetConfig {
        limit_usd: row.0,
        period,
        hourly_limit_usd: row.2,
        per_run_reserve_usd: row.3,
        time_cost_per_hour_usd: row.4,
    })
}

pub async fn set_budget_config(pool: &SqlitePool, cfg: &BudgetConfig) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE autopilot_global
         SET budget_limit_usd = ?, budget_period = ?, budget_hourly_limit_usd = ?,
             budget_per_run_reserve_usd = ?, budget_time_cost_per_hour_usd = ?",
    )
    .bind(cfg.limit_usd)
    .bind(cfg.period.as_db_str())
    .bind(cfg.hourly_limit_usd)
    .bind(cfg.per_run_reserve_usd)
    .bind(cfg.time_cost_per_hour_usd)
    .execute(pool)
    .await?;
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Budget);
    Ok(())
}

/// Calendar-anchored start of the current budget window, in UTC.
fn window_start(period: BudgetPeriod, now: DateTime<Utc>) -> DateTime<Utc> {
    let day = match period {
        BudgetPeriod::Daily => now.date_naive(),
        BudgetPeriod::Weekly => {
            let back = now.weekday().num_days_from_monday() as i64;
            now.date_naive() - chrono::Duration::days(back)
        }
        BudgetPeriod::Monthly => now.date_naive().with_day(1).expect("day 1 is always valid"),
    };
    day.and_hms_opt(0, 0, 0)
        .expect("midnight is valid")
        .and_utc()
}

// (session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens, num_turns,
// created_at, completed_at)
type RawRow = (
    Option<String>,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The modes that count as autonomy spend, and this list IS the definition of the phrase.
///
/// `assistant` is deliberately absent: a chat turn is one message a person typed and is waiting on,
/// and pausing it because the night's jobs were expensive would silence the remote control rather
/// than restrain the agent.
///
/// `council` is deliberately PRESENT, and it is the closer call of the two. A council is also
/// something a person asked for and is watching — but the voice pillar is exempt because it spends
/// nothing, and a chat is exempt because it is one turn; a council is up to eight cloud invocations
/// plus a chairman from one sentence, which is the shape of spend this ceiling exists to bound.
/// `council::start` checks the ceiling ONCE before the first seat, so the money it counts here is
/// money already spent rather than money it might refuse midway.
/// Every run that counts as autonomy spend. The mode list in the query IS the definition of the
/// phrase, so what is left out of it is as much a decision as what is in.
///
/// `assistant` is deliberately absent: a chat turn is one message a person typed and is waiting on,
/// and pausing it because the night's jobs were expensive would silence the remote control rather
/// than restrain the agent.
///
/// `council` is deliberately present, and it is the closer call of the two. A council is also
/// something a person asked for and is watching — but a chat is exempt because it is ONE turn, and
/// a council is up to eight cloud invocations plus a chairman from one sentence, which is exactly
/// the shape of spend this ceiling exists to bound. `council::start` reads the ceiling once, before
/// the first seat, so what this counts is money already spent rather than money it might refuse
/// halfway through.
///
/// **`OR from_relay_id IS NOT NULL`, not `'assistant'` added to the mode list.** A relay-born turn
/// is a chat turn nobody was at the keyboard for — `relay::admit` wrote it because ANOTHER
/// conversation asked, not because a person typed into this one — and that is precisely the gap
/// the paragraph above leaves: `assistant` is exempt on the strength of a person waiting on it, and
/// a relayed turn has no person waiting on it at all. Adding `'assistant'` to the mode list would
/// count the wrong turns to close that gap: every keyboard-typed message would start counting
/// against a ceiling built for UNATTENDED spend, and would be refused mid-conversation over money
/// its own owner chose, right then, to spend — the opposite of what this list exists to protect.
/// `from_relay_id IS NOT NULL` counts the right ones without touching the ones a person is
/// answering: it is `NULL` for every turn a person or Telegram wrote, by construction of the same
/// INSERT that also sets `mode = 'assistant'` (`assistant::send_message_inner`'s own doc), and set
/// on nothing else this list already reaches — every mode above is already counted by name, and
/// none of them is ever relay-born.
///
/// **Bounded by `since` in SQL, and read from a covering index.** The callers only want runs that
/// were still spending when their window opened (`overlaps_window`), so the query drops every run
/// that finished well before it. The bound is a prefilter, one minute wide of `since` and compared
/// as text against the stored RFC 3339 strings; the exact test stays `overlaps_window` in Rust.
/// Every column read here is in `runs_spend_cover` (migration 0320), so SQLite never touches the
/// table rows: the cost columns were added by `ALTER TABLE` and sit after `stdout` in the row, and
/// reaching them walked each run's transcript overflow pages — about a gigabyte per call, which on
/// 2026-11-21 held all twelve pool connections and starved every other query.
async fn autonomous_rows(pool: &SqlitePool, since: DateTime<Utc>) -> sqlx::Result<Vec<SpendRow>> {
    let bound = since
        .checked_sub_signed(chrono::Duration::minutes(1))
        .unwrap_or(since)
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let raw: Vec<RawRow> = sqlx::query_as(
        "SELECT session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens, num_turns,
                created_at, completed_at, model_watch, model_requested_at
         FROM runs INDEXED BY runs_spend_cover
         WHERE (completed_at IS NULL OR completed_at >= ?1)
           AND (mode IN ('shadow', 'worktree', 'email_triage', 'council', 'team')
                OR from_relay_id IS NOT NULL)",
    )
    .bind(bound)
    .fetch_all(pool)
    .await?;
    spend_rows(raw)
}

/// The runs one job has spent money on.
///
/// Not filtered by mode, unlike the global figure: every run carrying this `job_id` was started by
/// the job, so the mode list would only be a way to miss one. Filtered by nothing else either —
/// a job's budget is for the whole job, and clipping it to a calendar window would let a job that
/// crossed midnight start again with a full purse.
async fn job_rows(pool: &SqlitePool, job_id: i64) -> sqlx::Result<Vec<SpendRow>> {
    let raw: Vec<RawRow> = sqlx::query_as(
        "SELECT session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens, num_turns,
                created_at, completed_at, model_watch, model_requested_at
         FROM runs
         WHERE job_id = ?",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;
    spend_rows(raw)
}

/// The relay-born runs downstream of `root_run_id`, the turn a person wrote that a relay chain
/// started from.
///
/// Walked downward through `chat_relays.sending_run_id` → `runs.from_relay_id`, so a fan-out — one
/// turn relaying to two conversations — counts both branches, which a walk up from the sending run
/// would not. `UNION`, not `UNION ALL`: a row cycle left by a hand-edit ends the recursion instead
/// of looping. The root itself is left out: it is the turn a person typed and was there for, the
/// same reason `autonomous_rows` leaves it out of the house ceiling.
async fn relay_chain_rows(pool: &SqlitePool, root_run_id: i64) -> sqlx::Result<Vec<SpendRow>> {
    let raw: Vec<RawRow> = sqlx::query_as(
        "WITH RECURSIVE chain(id) AS (
             SELECT ?
             UNION
             SELECT r.id FROM runs r
               JOIN chat_relays c ON r.from_relay_id = c.id
               JOIN chain ON c.sending_run_id = chain.id
         )
         SELECT session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens, num_turns,
                created_at, completed_at, model_watch, model_requested_at
         FROM runs
         WHERE id IN chain AND from_relay_id IS NOT NULL",
    )
    .bind(root_run_id)
    .fetch_all(pool)
    .await?;
    spend_rows(raw)
}

/// What the relay chain started by `root_run_id` has spent, with the arithmetic of the house
/// ceiling: a known cost as reported, an unknown one (a turn still running) from elapsed time.
pub async fn relay_chain_spend(
    pool: &SqlitePool,
    root_run_id: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<f64> {
    let cfg = load_budget_config(pool).await?;
    let rows = relay_chain_rows(pool, root_run_id).await?;
    Ok(compute_spend(&rows, now, &cfg))
}

/// The ceiling one relay chain may spend before it is refused another hop (0194).
pub async fn load_relay_chain_limit(pool: &SqlitePool) -> sqlx::Result<f64> {
    sqlx::query_scalar("SELECT relay_chain_limit_usd FROM autopilot_global LIMIT 1")
        .fetch_one(pool)
        .await
}

pub async fn set_relay_chain_limit(pool: &SqlitePool, limit_usd: f64) -> sqlx::Result<()> {
    sqlx::query("UPDATE autopilot_global SET relay_chain_limit_usd = ?")
        .bind(limit_usd)
        .execute(pool)
        .await
        .map(|_| ())
}

/// What one project's runs cost over a window, for the workspace's cost reading.
///
/// The third sibling of the two above, and here rather than in `project/readings.rs` for the reason
/// the note below already gives: what a run contributed to spend is decided in one place. A reading
/// that computed its own total would drift from the ceiling that governs the same runs, and the two
/// numbers disagreeing on the same screen is worse than either being slightly wrong.
///
/// Not filtered by mode, unlike the global figure. That list exists to say what the *ceiling*
/// restrains — a chat turn is exempt because a person is waiting on it — but the question here is
/// what this project cost, and money a person spent interactively is money the project cost.
///
/// The window is on `created_at`: a run that started inside it belongs to it, even if it finished
/// after. The alternative would move a long run between windows depending on when it was asked.
pub async fn project_spend(
    pool: &SqlitePool,
    project_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> sqlx::Result<crate::project::readings::Cost> {
    let cfg = load_budget_config(pool).await?;
    let raw: Vec<RawRow> = sqlx::query_as(
        "SELECT session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens, num_turns,
                created_at, completed_at, model_watch, model_requested_at
         FROM runs
         WHERE project_id = ? AND created_at >= ? AND created_at < ?",
    )
    .bind(project_id)
    .bind(since.to_rfc3339())
    .bind(now.to_rfc3339())
    .fetch_all(pool)
    .await?;

    let rows = spend_rows(raw)?;
    Ok(crate::project::readings::Cost {
        usd: compute_spend(&rows, now, &cfg)
            + judge_spend(
                pool,
                Some(since),
                Some(now),
                JudgeSpendScope::Project(project_id),
            )
            .await?,
        runs: rows.len() as i64,
    })
}

/// Whose judge calls a spend reader is asking about.
pub enum JudgeSpendScope<'a> {
    /// Every judge call. The judge is only consulted for `shadow` and `worktree` runs, both on the
    /// autonomy list `autonomous_rows` spells out, so "all" IS the autonomous figure.
    All,
    Project(&'a str),
    Job(i64),
}

/// Spec A D12: what the judge cost, summed on its own from `judge_verdicts.cost_usd` and `judge_resolutions.cost_usd` (spec B D13) and never
/// written into `runs.cost_usd` (that column is overwritten when a run terminates, and NULL there
/// is the "approximate from the time" signal `compute_spend` reads). Every consultation counts,
/// observation included: it costs money before the judge decides anything.
///
/// `since`/`until` bound each table's `created_at`; a verdict is instantaneous, so there is no
/// overlap question like `overlaps_window`'s. Three spelled-out queries, each summing both tables, rather than one assembled,
/// for the reason `spend_rows` gives.
pub async fn judge_spend(
    pool: &SqlitePool,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    scope: JudgeSpendScope<'_>,
) -> sqlx::Result<f64> {
    let since = since.map(|at| at.to_rfc3339());
    let until = until.map(|at| at.to_rfc3339());
    match scope {
        JudgeSpendScope::All => {
            sqlx::query_scalar(
                "SELECT
                   (SELECT COALESCE(SUM(cost_usd), 0.0) FROM judge_verdicts
                    WHERE (?1 IS NULL OR created_at >= ?1) AND (?2 IS NULL OR created_at < ?2))
                 + (SELECT COALESCE(SUM(cost_usd), 0.0) FROM judge_resolutions
                    WHERE (?1 IS NULL OR created_at >= ?1) AND (?2 IS NULL OR created_at < ?2))",
            )
            .bind(since)
            .bind(until)
            .fetch_one(pool)
            .await
        }
        JudgeSpendScope::Project(project_id) => {
            sqlx::query_scalar(
                "SELECT
                   (SELECT COALESCE(SUM(judge_verdicts.cost_usd), 0.0) FROM judge_verdicts
                    JOIN runs ON runs.id = judge_verdicts.run_id
                    WHERE runs.project_id = ?3
                      AND (?1 IS NULL OR judge_verdicts.created_at >= ?1)
                      AND (?2 IS NULL OR judge_verdicts.created_at < ?2))
                 + (SELECT COALESCE(SUM(judge_resolutions.cost_usd), 0.0) FROM judge_resolutions
                    JOIN runs ON runs.id = judge_resolutions.run_id
                    WHERE runs.project_id = ?3
                      AND (?1 IS NULL OR judge_resolutions.created_at >= ?1)
                      AND (?2 IS NULL OR judge_resolutions.created_at < ?2))",
            )
            .bind(since)
            .bind(until)
            .bind(project_id)
            .fetch_one(pool)
            .await
        }
        JudgeSpendScope::Job(job_id) => {
            sqlx::query_scalar(
                "SELECT
                   (SELECT COALESCE(SUM(judge_verdicts.cost_usd), 0.0) FROM judge_verdicts
                    JOIN runs ON runs.id = judge_verdicts.run_id
                    WHERE runs.job_id = ?3
                      AND (?1 IS NULL OR judge_verdicts.created_at >= ?1)
                      AND (?2 IS NULL OR judge_verdicts.created_at < ?2))
                 + (SELECT COALESCE(SUM(judge_resolutions.cost_usd), 0.0) FROM judge_resolutions
                    JOIN runs ON runs.id = judge_resolutions.run_id
                    WHERE runs.job_id = ?3
                      AND (?1 IS NULL OR judge_resolutions.created_at >= ?1)
                      AND (?2 IS NULL OR judge_resolutions.created_at < ?2))",
            )
            .bind(since)
            .bind(until)
            .bind(job_id)
            .fetch_one(pool)
            .await
        }
    }
}

/// One run timestamp, parsed the way every spend reader parses it. `pub` so the analytics
/// read (`analytics/sessions.rs`) prices runs from the same instants the ceiling does.
pub fn parse_run_timestamp(value: &str) -> sqlx::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|error| sqlx::Error::Protocol(format!("invalid run timestamp {value}: {error}")))
}

/// Spelled out twice above rather than assembled, because sqlx refuses SQL built at runtime — a
/// guard worth keeping. What the two queries share is the parsing, and that lives here so a
/// timestamp cannot come to mean two different things depending on which limit is asking.
fn spend_rows(raw: Vec<RawRow>) -> sqlx::Result<Vec<SpendRow>> {
    let parse = parse_run_timestamp;

    raw.into_iter()
        .map(
            |(
                session_id,
                cost_usd,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                num_turns,
                created_at,
                completed_at,
                model_watch,
                model_requested_at,
            )| {
                Ok(SpendRow {
                    session_id,
                    cost_usd,
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    num_turns,
                    created_at: parse(&created_at)?,
                    completed_at: completed_at.as_deref().map(parse).transpose()?,
                    model_watch,
                    model_requested_at,
                })
            },
        )
        .collect()
}

/// What one job has spent, all of it, summed run by run exactly as the global figure is.
///
/// The same arithmetic as the house limit and deliberately so: a resumed node and the run it
/// resumed each reported their own invocation, so both count, and a run whose cost the CLI never
/// reported is approximated from elapsed time rather than treated as free — *failing to measure a
/// cost cannot mean treating it as zero* (decision of 2026-07-20).
pub async fn job_spend(pool: &SqlitePool, job_id: i64, now: DateTime<Utc>) -> sqlx::Result<f64> {
    let cfg = load_budget_config(pool).await?;
    let rows = job_rows(pool, job_id).await?;
    Ok(compute_spend(&rows, now, &cfg)
        + judge_spend(pool, None, None, JudgeSpendScope::Job(job_id)).await?)
}

/// Total autonomous spend in the current budget window (calendar-anchored in UTC by the configured period).
///
/// A run counts if it was still spending when the window opened, by the same rule and for the same
/// reason as `hourly_spend`: `created_at >= since` left a run begun before midnight and still going
/// after it out of the new day altogether. A known cost counts whole, an approximated one for its
/// time inside the window.
pub async fn window_spend(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<f64> {
    let cfg = load_budget_config(pool).await?;
    let since = window_start(cfg.period, now);
    let rows: Vec<SpendRow> = autonomous_rows(pool, since)
        .await?
        .into_iter()
        .filter(|row| overlaps_window(row, since))
        .map(|row| SpendRow {
            created_at: row.created_at.max(since),
            ..row
        })
        .collect();
    Ok(compute_spend(&rows, now, &cfg)
        + judge_spend(pool, Some(since), None, JudgeSpendScope::All).await?)
}

/// PURE: whether a run was still spending at some point in `[since, now]`.
///
/// The test used to be `created_at >= since`, which asks when a run STARTED rather than whether it
/// was running. A run that began 61 minutes ago and is burning money right now was invisible to
/// the hourly cap — and it is the long expensive run, not the short one, that the cap exists to
/// catch. A run is in the window if it had not finished when the window opened.
fn overlaps_window(row: &SpendRow, since: DateTime<Utc>) -> bool {
    row.completed_at.unwrap_or(DateTime::<Utc>::MAX_UTC) >= since
}

/// Total autonomous spend in the trailing 60 minutes (independent of the window boundary).
///
/// Counted in full rather than apportioned to the part of the run inside the hour. Splitting a
/// reported cost across time would be inventing a spending curve the CLI never reports, and it
/// would contradict this module's own rule that a known cost is authoritative. Counting in full
/// over-counts a run that finished early in the hour, which is the direction a limit should round:
/// a $40 run that ended twenty minutes ago is recent spending, and it drops out an hour later.
pub async fn hourly_spend(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<f64> {
    let cfg = load_budget_config(pool).await?;
    let since = now - chrono::Duration::hours(1);
    let rows: Vec<SpendRow> = autonomous_rows(pool, since)
        .await?
        .into_iter()
        .filter(|row| overlaps_window(row, since))
        .map(|row| SpendRow {
            // Only for the rows whose cost is approximated from elapsed time: there the model
            // already says cost is linear in duration, so clipping the start to the window is that
            // model applied, not a new one. `cost_usd` ignores this field entirely, which is what
            // keeps a known cost whole and authoritative.
            created_at: row.created_at.max(since),
            ..row
        })
        .collect();
    Ok(compute_spend(&rows, now, &cfg)
        + judge_spend(pool, Some(since), None, JudgeSpendScope::All).await?)
}

async fn evaluate_budget(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<BudgetDecision> {
    let cfg = load_budget_config(pool).await?;

    if let Some(limit) = cfg.limit_usd {
        let spent = window_spend(pool, now).await?;
        if spent + cfg.per_run_reserve_usd > limit {
            return Ok(BudgetDecision::Pause {
                reason: format!(
                    "window spend ${spent:.2} + ${:.2} reserve would exceed the ${limit:.2} limit",
                    cfg.per_run_reserve_usd
                ),
                kind: PauseKind::Window,
                source: PAUSE_SOURCE,
            });
        }
    }

    if let Some(hourly_limit) = cfg.hourly_limit_usd {
        let spent = hourly_spend(pool, now).await?;
        if spent + cfg.per_run_reserve_usd > hourly_limit {
            return Ok(BudgetDecision::Pause {
                reason: format!(
                    "hourly spend ${spent:.2} + ${:.2} reserve would exceed the ${hourly_limit:.2} hourly limit",
                    cfg.per_run_reserve_usd
                ),
                kind: PauseKind::Transient,
                source: PAUSE_SOURCE,
            });
        }
    }

    Ok(BudgetDecision::Allow)
}

/// Whether the budget currently permits starting a new proactive run. Fails closed (Pause) on any error.
pub async fn budget_permits_new_run(pool: &SqlitePool, now: DateTime<Utc>) -> BudgetDecision {
    match evaluate_budget(pool, now).await {
        Ok(decision) => decision,
        // Transient, deliberately: a database that would not answer says nothing about how much has
        // been spent. Calling it a window ceiling would end a job outright over a read that may well
        // succeed thirty seconds later, and the failure would be indistinguishable from a real one.
        Err(error) => BudgetDecision::Pause {
            reason: format!("budget check failed, pausing to be safe: {error}"),
            kind: PauseKind::Transient,
            source: PAUSE_SOURCE,
        },
    }
}

/// The budget as the wire and the channel texts show it: the configuration, what has been spent
/// against it and whether a new run would be admitted right now.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BudgetSnapshot {
    pub limit_usd: Option<f64>,
    pub period: String,
    pub hourly_limit_usd: Option<f64>,
    pub per_run_reserve_usd: f64,
    pub time_cost_per_hour_usd: f64,
    pub window_spend_usd: f64,
    pub hourly_spend_usd: f64,
    pub paused: bool,
    pub reason: Option<String>,
    /// The spend ceiling of one relay chain (0194) — beside the house budget, not part of it.
    pub relay_chain_limit_usd: f64,
}

/// Reads the whole budget picture at `now`. Errors only when a read fails; a pause is a value.
pub async fn snapshot(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<BudgetSnapshot> {
    let config = load_budget_config(pool).await?;
    let window_spend_usd = window_spend(pool, now).await?;
    let hourly_spend_usd = hourly_spend(pool, now).await?;
    let relay_chain_limit_usd = load_relay_chain_limit(pool).await?;
    let (paused, reason) = match budget_permits_new_run(pool, now).await {
        BudgetDecision::Allow => (false, None),
        BudgetDecision::Pause { reason, .. } => (true, Some(reason)),
    };
    Ok(BudgetSnapshot {
        limit_usd: config.limit_usd,
        period: config.period.as_db_str().to_string(),
        hourly_limit_usd: config.hourly_limit_usd,
        per_run_reserve_usd: config.per_run_reserve_usd,
        time_cost_per_hour_usd: config.time_cost_per_hour_usd,
        window_spend_usd,
        hourly_spend_usd,
        paused,
        reason,
        relay_chain_limit_usd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[tokio::test]
    async fn fresh_db_returns_default_budget_config() {
        let pool = test_pool().await;

        assert_eq!(
            load_budget_config(&pool).await.unwrap(),
            BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            }
        );
    }

    #[tokio::test]
    async fn wake_signal_set_budget_config_bumps_budget() {
        let pool = test_pool().await;
        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Budget);
        let before = *rx.borrow();
        let config = BudgetConfig {
            limit_usd: Some(5.0),
            period: BudgetPeriod::Daily,
            hourly_limit_usd: None,
            per_run_reserve_usd: 0.5,
            time_cost_per_hour_usd: 3.0,
        };

        set_budget_config(&pool, &config).await.unwrap();

        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }

    #[tokio::test]
    async fn set_then_load_round_trips() {
        let pool = test_pool().await;
        let config = BudgetConfig {
            limit_usd: Some(100.0),
            period: BudgetPeriod::Weekly,
            hourly_limit_usd: Some(10.0),
            per_run_reserve_usd: 1.0,
            time_cost_per_hour_usd: 2.5,
        };

        set_budget_config(&pool, &config).await.unwrap();

        assert_eq!(load_budget_config(&pool).await.unwrap(), config);
    }

    #[tokio::test]
    async fn period_db_str_round_trips() {
        for period in [
            BudgetPeriod::Daily,
            BudgetPeriod::Weekly,
            BudgetPeriod::Monthly,
        ] {
            assert_eq!(BudgetPeriod::from_db_str(period.as_db_str()), Some(period));
        }

        assert_eq!(BudgetPeriod::from_db_str("yearly"), None);
    }

    fn ts(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cfg(time_rate: f64) -> BudgetConfig {
        BudgetConfig {
            limit_usd: None,
            period: BudgetPeriod::Monthly,
            hourly_limit_usd: None,
            per_run_reserve_usd: 0.5,
            time_cost_per_hour_usd: time_rate,
        }
    }

    fn approx(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
    }

    #[test]
    fn time_approx_keeps_its_floor_even_when_usage_was_reported() {
        let measured = SpendRow {
            session_id: Some("measured".into()),
            cost_usd: None,
            input_tokens: Some(1000),
            output_tokens: Some(500),
            cache_read_tokens: Some(20_000),
            num_turns: Some(12),
            created_at: ts("2026-07-20T10:00:00Z"),
            completed_at: Some(ts("2026-07-20T10:00:30Z")),
            model_watch: None,
            model_requested_at: None,
        };
        let now = ts("2026-07-20T11:00:00Z");

        // Usage without a reported price cannot make an unknown-cost run free or cheaper.
        approx(time_approx(&measured, now, 3.0), 0.05);
    }

    #[test]
    fn single_completed_run_counts_its_cost() {
        let rows = vec![SpendRow {
            session_id: Some("s1".into()),
            cost_usd: Some(0.5),
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-07-20T10:00:00Z"),
            completed_at: Some(ts("2026-07-20T10:05:00Z")),
            model_watch: None,
            model_requested_at: None,
        }];
        approx(
            compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0)),
            0.5,
        );
    }

    #[test]
    fn a_resumed_session_counts_every_run_it_was_split_into() {
        // A paused run (no result -> cost None, 30 min -> 1.5 at $3/h) then its resume, which
        // reports its own invocation and nothing before it: 1.5 + 0.9. Counting only the 0.9 is
        // the undercount `compute_spend` describes.
        let rows = vec![
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:00:00Z"),
                completed_at: Some(ts("2026-07-20T10:30:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: Some(0.9),
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:40:00Z"),
                completed_at: Some(ts("2026-07-20T10:50:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
        ];
        approx(
            compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0)),
            2.4,
        );
    }

    #[test]
    fn a_later_smaller_report_cannot_erase_spend_already_counted() {
        // What the old per-session maximum was defending, and summing still holds it: a resume
        // that reports LESS than the session already spent — which is simply what a cheap turn
        // after an expensive one looks like — must not wipe out real money and reopen the budget
        // gate. Nothing is replaced, so the earlier 40 stays counted beside the 0.02.
        let rows = vec![
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: Some(40.0),
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:00:00Z"),
                completed_at: Some(ts("2026-07-20T10:30:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: Some(0.02),
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:40:00Z"),
                completed_at: Some(ts("2026-07-20T10:50:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
        ];
        approx(
            compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0)),
            40.02,
        );
    }

    #[test]
    fn null_cost_run_is_approximated_by_time_never_zero() {
        // 30 min of runtime at $3/h = $1.50.
        let rows = vec![SpendRow {
            session_id: Some("s1".into()),
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-07-20T10:00:00Z"),
            completed_at: Some(ts("2026-07-20T10:30:00Z")),
            model_watch: None,
            model_requested_at: None,
        }];
        let spent = compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0));
        assert!(spent > 0.0);
        approx(spent, 1.5);
    }

    #[test]
    fn session_without_real_cost_sums_time_approx() {
        // Two rows, same session, both cost None, 30 min each -> 1.5 + 1.5 = 3.0.
        let rows = vec![
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:00:00Z"),
                completed_at: Some(ts("2026-07-20T10:30:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
            SpendRow {
                session_id: Some("s1".into()),
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:40:00Z"),
                completed_at: Some(ts("2026-07-20T11:10:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
        ];
        approx(
            compute_spend(&rows, ts("2026-07-20T12:00:00Z"), &cfg(3.0)),
            3.0,
        );
    }

    #[test]
    fn zero_duration_null_cost_run_is_floored_not_zero() {
        // completed_at == created_at -> duration floored to 60s -> (60/3600)*3.0 = 0.05.
        let rows = vec![SpendRow {
            session_id: Some("s1".into()),
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-07-20T10:00:00Z"),
            completed_at: Some(ts("2026-07-20T10:00:00Z")),
            model_watch: None,
            model_requested_at: None,
        }];
        approx(
            compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0)),
            0.05,
        );
    }

    #[test]
    fn sessionless_rows_count_independently() {
        // No session_id -> each row is its own unit: 0.2 (real) + 1.5 (30 min approx) = 1.7.
        let rows = vec![
            SpendRow {
                session_id: None,
                cost_usd: Some(0.2),
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:00:00Z"),
                completed_at: Some(ts("2026-07-20T10:05:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
            SpendRow {
                session_id: None,
                cost_usd: None,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                num_turns: None,
                created_at: ts("2026-07-20T10:00:00Z"),
                completed_at: Some(ts("2026-07-20T10:30:00Z")),
                model_watch: None,
                model_requested_at: None,
            },
        ];
        approx(
            compute_spend(&rows, ts("2026-07-20T11:00:00Z"), &cfg(3.0)),
            1.7,
        );
    }

    #[test]
    fn running_row_uses_now_for_duration() {
        // No completed_at -> duration is now - created_at = 30 min -> 1.5.
        let rows = vec![SpendRow {
            session_id: Some("s1".into()),
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-07-20T10:00:00Z"),
            completed_at: None,
            model_watch: None,
            model_requested_at: None,
        }];
        approx(
            compute_spend(&rows, ts("2026-07-20T10:30:00Z"), &cfg(3.0)),
            1.5,
        );
    }

    /// The shape of run 900677: no reported cost, open 44.6 hours. Uncapped that was $133.71 at
    /// $3/h; the approximation stops at four hours, $12, whether the run has ended or is still open
    /// and measured to `now`.
    #[test]
    fn an_unreported_cost_is_capped_at_four_hours() {
        let ended = SpendRow {
            session_id: Some("forgotten".into()),
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-10-15T20:10:41Z"),
            completed_at: Some(ts("2026-10-17T16:44:50Z")),
            model_watch: None,
            model_requested_at: None,
        };
        let open = SpendRow {
            completed_at: None,
            model_watch: None,
            model_requested_at: None,
            ..ended.clone()
        };
        let now = ts("2026-10-18T00:00:00Z");

        approx(compute_spend(&[ended], now, &cfg(3.0)), 12.0);
        approx(compute_spend(&[open], now, &cfg(3.0)), 12.0);
        approx(
            time_approx_usd(ts("2026-10-15T20:10:41Z"), ts("2026-10-17T16:44:50Z"), 3.0),
            12.0,
        );
    }

    /// The cap is a ceiling and nothing else: a run that ran less than four hours is approximated
    /// exactly as before, three hours at $3/h being $9.
    #[test]
    fn an_unreported_cost_under_the_cap_is_unchanged() {
        let rows = vec![SpendRow {
            session_id: Some("s1".into()),
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            num_turns: None,
            created_at: ts("2026-07-20T09:00:00Z"),
            completed_at: Some(ts("2026-07-20T12:00:00Z")),
            model_watch: None,
            model_requested_at: None,
        }];
        approx(
            compute_spend(&rows, ts("2026-07-20T13:00:00Z"), &cfg(3.0)),
            9.0,
        );
    }

    fn unwatched_or_armed(watch: Option<&str>, requested: Option<&str>, terminal: bool) -> f64 {
        unmeasured_usd(
            ts("2026-10-01T10:00:00Z"),
            ts("2026-10-01T11:00:00Z"),
            watch,
            requested,
            terminal,
            3.0,
        )
    }

    #[test]
    fn an_unwatched_run_keeps_the_time_estimate() {
        approx(unwatched_or_armed(None, None, true), 3.0);
        approx(unwatched_or_armed(None, None, false), 3.0);
    }

    #[test]
    fn an_armed_run_that_ended_before_any_request_costs_nothing() {
        approx(
            unwatched_or_armed(Some("2026-10-01T10:00:00Z"), None, true),
            0.0,
        );
    }

    #[test]
    fn an_armed_run_still_open_is_still_estimated() {
        approx(
            unwatched_or_armed(Some("2026-10-01T10:00:00Z"), None, false),
            3.0,
        );
    }

    #[test]
    fn a_requested_run_without_a_cost_is_still_estimated() {
        approx(
            unwatched_or_armed(
                Some("2026-10-01T10:00:00Z"),
                Some("2026-10-01T10:00:05Z"),
                true,
            ),
            3.0,
        );
    }

    /// The SQL bound only drops runs that finished before the window opened: a run still going, one
    /// that finished inside the window and one that finished a few seconds after `since` all come
    /// back, and `overlaps_window` stays the exact test.
    #[tokio::test]
    async fn autonomous_rows_drops_only_runs_finished_before_the_window() {
        let pool = test_pool().await;
        for (created, completed) in [
            ("2026-07-09T08:00:00Z", Some("2026-07-09T09:00:00Z")),
            ("2026-07-09T23:00:00Z", Some("2026-07-10T00:00:03.5+00:00")),
            ("2026-07-10T01:00:00Z", Some("2026-07-10T02:00:00Z")),
            ("2026-07-09T22:00:00Z", None),
        ] {
            sqlx::query(
                "INSERT INTO runs (prompt, status, mode, created_at, completed_at)
                 VALUES ('p', 'cancelled', 'worktree', ?, ?)",
            )
            .bind(created)
            .bind(completed)
            .execute(&pool)
            .await
            .unwrap();
        }

        let since = ts("2026-07-10T00:00:00Z");
        let rows = autonomous_rows(&pool, since).await.unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| overlaps_window(row, since)));
        assert_eq!(
            autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
                .await
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn the_ceiling_counts_nothing_for_a_run_that_never_requested() {
        let pool = test_pool().await;
        for (watch, requested) in [
            (Some("2026-07-10T09:00:00Z"), None),
            (Some("2026-07-10T09:00:00Z"), Some("2026-07-10T09:00:05Z")),
        ] {
            sqlx::query(
                "INSERT INTO runs (prompt, status, mode, created_at, completed_at, model_watch,
                                   model_requested_at)
                 VALUES ('p', 'cancelled', 'worktree', '2026-07-10T09:00:00Z',
                         '2026-07-10T10:00:00Z', ?, ?)",
            )
            .bind(watch)
            .bind(requested)
            .execute(&pool)
            .await
            .unwrap();
        }

        let rows = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        // Only the run that may have reached the model is priced: one hour at the default $3/h.
        approx(
            compute_spend(&rows, ts("2026-07-10T12:00:00Z"), &cfg(3.0)),
            3.0,
        );
    }

    /// Migration 0213 gives a superseded run back the time it paused, so an unmeasured one is
    /// priced for the four minutes it ran and not for the 30.9 hours its approval took (the shape
    /// of run 900428). Seeded between 0212 and 0213: a fresh database reaches the UPDATE with no
    /// rows in it. Only the repaired run is unmeasured, so the total is its price alone.
    #[tokio::test]
    async fn a_superseded_run_with_no_cost_is_priced_up_to_its_pause() {
        let pool = crate::testdb::pool_migrated_through(212).await;
        let approved = "2026-08-08T16:58:00Z";
        for (id, status, cost) in [
            (1, "superseded", None),
            (2, "superseded", Some(0.0)),
            (3, "completed", Some(0.0)),
            (4, "superseded", Some(0.0)),
        ] {
            sqlx::query(
                "INSERT INTO runs (id, prompt, status, mode, cost_usd, created_at, completed_at)
                 VALUES (?, 'p', ?, 'worktree', ?, '2026-08-07T10:00:00Z', ?)",
            )
            .bind(id)
            .bind(status)
            .bind(cost)
            .bind(approved)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Run 1 asked twice and the later ask is its pause; mixed UTC spellings on purpose. Run 2
        // has no proposal, run 3 did not supersede, and run 4's only proposal predates the run.
        for (run_id, created_at) in [
            (1, "2026-08-07T10:01:00+00:00"),
            (1, "2026-08-07T10:04:00+00:00"),
            (3, "2026-08-07T10:04:00+00:00"),
            (4, "2026-08-07T09:00:00+00:00"),
        ] {
            sqlx::query(
                "INSERT INTO proposals (kind, status, run_id, reasoning, created_at, decided_at)
                 VALUES ('action-approval', 'approved', ?, 'r', ?, ?)",
            )
            .bind(run_id)
            .bind(created_at)
            .bind(approved)
            .execute(&pool)
            .await
            .unwrap();
        }

        crate::testdb::apply_migrations_after(&pool, 212).await;

        let ends: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, completed_at FROM runs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            ends,
            vec![
                (1, "2026-08-07T10:04:00+00:00".to_owned()),
                (2, approved.to_owned()),
                (3, approved.to_owned()),
                (4, approved.to_owned()),
            ]
        );
        let rows = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        // Four minutes at $3/h, where the approval time would have hit the four-hour cap ($12).
        approx(
            compute_spend(&rows, ts("2026-08-09T00:00:00Z"), &cfg(3.0)),
            0.2,
        );
    }

    async fn insert_run(
        pool: &SqlitePool,
        mode: &str,
        session_id: Option<&str>,
        cost_usd: Option<f64>,
        created_at: &str,
        completed_at: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, session_id, cost_usd, created_at, completed_at)
             VALUES ('p', 'completed', ?, ?, ?, ?, ?)",
        )
        .bind(mode)
        .bind(session_id)
        .bind(cost_usd)
        .bind(created_at)
        .bind(completed_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_gate_execution_is_not_an_autonomous_row() {
        // This test cannot fail, and is kept only long enough to say so where someone looking for
        // the property will find it. `run_gate(worktree, command, timeout)` takes no pool and
        // `gate.rs` contains no SQL, so it is structurally incapable of writing a row; the two
        // counts below read the same empty table and compare 0 to 0. It was cited during the
        // instrumentation series as evidence that the gate stays out of the autonomy budget, which
        // is the mistake this comment exists to stop repeating: a test that exists is not a
        // property that holds.
        //
        // The real claim — that the gate costs the budget nothing because `completed_at` is captured
        // before it runs — is pinned by `runs::tests::a_gate_is_not_billed_to_the_run_it_measures`,
        // which can fail. Delete this one once that is habit rather than news.
        let pool = test_pool().await;
        let before = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        let after = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        assert_eq!(after.len(), before.len());
    }

    /// Every mode the house spends money on without being watched, and the one it does not.
    ///
    /// A department is up to `max_parallel` cloud specialists times `max_rounds`, which makes it
    /// the fastest way to spend in this codebase — leaving it out of the count would have made the
    /// house budget silently stop measuring the largest thing it governs. Asserted mode by mode so
    /// that adding an autonomous mode and forgetting the `WHERE` fails here.
    #[tokio::test]
    async fn every_autonomous_mode_is_counted_and_an_attended_one_is_not() {
        let pool = test_pool().await;
        for (index, mode) in ["shadow", "worktree", "email_triage", "council", "team"]
            .into_iter()
            .enumerate()
        {
            insert_run(
                &pool,
                mode,
                Some(&format!("session-{index}")),
                Some(1.0),
                "2026-07-10T09:00:00Z",
                Some("2026-07-10T09:10:00Z"),
            )
            .await;
        }
        // The desktop app's own turns: somebody is at the screen paying attention, so they are the
        // person's spending and not the machine's.
        insert_run(
            &pool,
            "assistant",
            Some("session-attended"),
            Some(1.0),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;

        let rows = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            5,
            "five autonomous modes should be counted and the attended one left out"
        );
    }

    /// The predicate this counts by is `from_relay_id IS NOT NULL`, not `mode = 'assistant'` —
    /// see `autonomous_rows`'s own doc for why the mode alone would count the wrong turns. Both
    /// rows below share `mode = 'assistant'`; only the relay-born one carries `from_relay_id`, and
    /// only it may count.
    ///
    /// `insert_run` cannot write the relay-born row — it has no `from_relay_id` parameter, and
    /// every other test in this file relies on that shape staying as it is — so this test writes
    /// that one row itself, directly, rather than widening a helper twenty-odd call sites share for
    /// a column only this test needs.
    #[tokio::test]
    async fn a_relay_born_run_counts_and_a_keyboard_typed_one_does_not() {
        let pool = test_pool().await;
        insert_run(
            &pool,
            "assistant",
            Some("session-typed"),
            Some(1.0),
            "2026-08-22T09:00:00Z",
            Some("2026-08-22T09:10:00Z"),
        )
        .await;
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, session_id, cost_usd, from_relay_id, \
             created_at, completed_at)
             VALUES ('p', 'completed', 'assistant', 'session-relayed', 1.0, 7, ?, ?)",
        )
        .bind("2026-08-22T09:00:00Z")
        .bind("2026-08-22T09:10:00Z")
        .execute(&pool)
        .await
        .unwrap();

        let rows = autonomous_rows(&pool, DateTime::<Utc>::MIN_UTC)
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "only the relay-born assistant turn should count toward the ceiling"
        );
        assert_eq!(rows[0].session_id.as_deref(), Some("session-relayed"));
    }

    #[tokio::test]
    async fn window_spend_counts_only_autonomous_runs_in_window() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z"); // default period = monthly -> window from 2026-07-01
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(1.0),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "shadow",
            Some("b"),
            Some(0.5),
            "2026-07-15T09:00:00Z",
            Some("2026-07-15T09:10:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "real",
            Some("c"),
            Some(5.0),
            "2026-07-12T09:00:00Z",
            Some("2026-07-12T09:10:00Z"),
        )
        .await; // excluded: manual
        insert_run(
            &pool,
            "worktree",
            Some("d"),
            Some(9.0),
            "2026-06-20T09:00:00Z",
            Some("2026-06-20T09:10:00Z"),
        )
        .await; // excluded: before window

        approx(window_spend(&pool, now).await.unwrap(), 1.5);
    }

    /// A council is up to eight cloud invocations plus a chairman, all from one sentence, and that
    /// is the shape of spend the window ceiling exists to bound.
    ///
    /// `assistant` beside it in this test is the contrast that makes the inclusion a decision rather
    /// than an oversight: a chat turn is also asked for by a person and is also watched by one, and
    /// it stays out because it is ONE turn — pausing it over the night's jobs would silence the
    /// remote control rather than restrain the agent.
    #[tokio::test]
    async fn council_runs_count_towards_the_window() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");
        insert_run(
            &pool,
            "council",
            Some("seat-a"),
            Some(0.7),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "council",
            Some("chairman"),
            Some(0.3),
            "2026-07-10T09:11:00Z",
            Some("2026-07-10T09:12:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "assistant",
            Some("chat"),
            Some(4.0),
            "2026-07-12T09:00:00Z",
            Some("2026-07-12T09:01:00Z"),
        )
        .await;

        approx(window_spend(&pool, now).await.unwrap(), 1.0);
    }

    #[tokio::test]
    async fn window_spend_counts_both_halves_of_a_resumed_session() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");
        // A paused original (no result cost, 30 min -> 1.5 at $3/h) then a resume reporting only
        // its own invocation: both are spend, 1.5 + 0.9.
        insert_run(
            &pool,
            "worktree",
            Some("s1"),
            None,
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:30:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "worktree",
            Some("s1"),
            Some(0.9),
            "2026-07-11T09:00:00Z",
            Some("2026-07-11T09:10:00Z"),
        )
        .await;

        approx(window_spend(&pool, now).await.unwrap(), 2.4);
    }

    #[tokio::test]
    async fn hourly_spend_counts_only_the_last_hour() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(0.4),
            "2026-07-20T11:30:00Z",
            Some("2026-07-20T11:40:00Z"),
        )
        .await; // within last hour
        insert_run(
            &pool,
            "worktree",
            Some("b"),
            Some(2.0),
            "2026-07-20T09:00:00Z",
            Some("2026-07-20T09:10:00Z"),
        )
        .await; // older today

        approx(hourly_spend(&pool, now).await.unwrap(), 0.4);
    }

    /// The hourly cap is a brake on bursts, and the run it most needs to see is the long expensive
    /// one — which was the single shape it could not see, because the test asked when a run started
    /// rather than whether it was running.
    #[tokio::test]
    async fn hourly_spend_sees_a_run_that_started_before_the_hour_and_is_still_going() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");
        // Started 90 minutes ago, still running, $40 reported so far.
        insert_run(
            &pool,
            "worktree",
            Some("long"),
            Some(40.0),
            "2026-07-20T10:30:00Z",
            None,
        )
        .await;

        approx(hourly_spend(&pool, now).await.unwrap(), 40.0);
    }

    /// Counted in full, not apportioned: splitting a reported cost across time would invent a
    /// spending curve the CLI never reports. Over-counting a run that ended early in the hour is
    /// the direction a limit should round, and it drops out an hour after it finishes.
    #[tokio::test]
    async fn a_known_cost_stays_whole_while_it_overlaps_the_hour() {
        let pool = test_pool().await;
        insert_run(
            &pool,
            "worktree",
            Some("spanning"),
            Some(40.0),
            "2026-07-20T09:00:00Z",
            Some("2026-07-20T11:30:00Z"),
        )
        .await;

        // Half an hour after it finished: still inside the trailing hour, counted whole.
        approx(
            hourly_spend(&pool, ts("2026-07-20T12:00:00Z"))
                .await
                .unwrap(),
            40.0,
        );
        // An hour and a minute after: gone.
        approx(
            hourly_spend(&pool, ts("2026-07-20T12:31:00Z"))
                .await
                .unwrap(),
            0.0,
        );
    }

    /// An unknown cost is approximated from elapsed time, so for those rows the linear model is the
    /// whole basis of the number — and clipping the start to the window is that model applied
    /// rather than a second one invented on top.
    #[tokio::test]
    async fn an_approximated_cost_counts_only_its_time_inside_the_hour() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Daily,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.0,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        // Three hours in, no reported cost, still running. Only the last hour is inside the window.
        insert_run(
            &pool,
            "worktree",
            Some("slow"),
            None,
            "2026-07-20T09:00:00Z",
            None,
        )
        .await;

        approx(
            hourly_spend(&pool, ts("2026-07-20T12:00:00Z"))
                .await
                .unwrap(),
            3.0,
        );
    }

    #[tokio::test]
    async fn hourly_spend_is_independent_of_window_across_midnight() {
        let pool = test_pool().await;
        // Daily window; at 00:30 UTC the previous hour is in YESTERDAY, before today's window start.
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Daily,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T00:30:00Z");
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(0.7),
            "2026-07-19T23:45:00Z",
            Some("2026-07-19T23:55:00Z"),
        )
        .await;

        approx(window_spend(&pool, now).await.unwrap(), 0.0); // before today's UTC midnight -> excluded
        approx(hourly_spend(&pool, now).await.unwrap(), 0.7); // within the trailing hour -> included
    }

    /// The window had the bug the hourly cap had: `created_at >= since` asks when a run STARTED,
    /// so a run begun at 23:00 and still spending at 01:00 counted nothing toward the new day — the
    /// long expensive run walking through the ceiling on a technicality. Same answer as the hourly
    /// cap: a run counts in a window it had not finished before, a known cost whole, an
    /// approximated one for its time inside the window.
    #[tokio::test]
    async fn window_spend_sees_a_run_that_straddles_the_window_start() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Daily,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.0,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T01:00:00Z");
        // Known cost, started yesterday, still running.
        insert_run(
            &pool,
            "worktree",
            Some("known"),
            Some(40.0),
            "2026-07-19T23:00:00Z",
            None,
        )
        .await;
        // Unknown cost, started yesterday, still running: only its hour inside today counts.
        insert_run(
            &pool,
            "worktree",
            Some("approximated"),
            None,
            "2026-07-19T22:00:00Z",
            None,
        )
        .await;
        // Finished before midnight: yesterday's spend, not today's.
        insert_run(
            &pool,
            "worktree",
            Some("done"),
            Some(9.0),
            "2026-07-19T20:00:00Z",
            Some("2026-07-19T21:00:00Z"),
        )
        .await;

        approx(window_spend(&pool, now).await.unwrap(), 43.0);
    }

    #[tokio::test]
    async fn allows_when_no_limit_configured() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(100.0),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Allow
        ));
    }

    #[tokio::test]
    async fn pauses_when_window_spend_plus_reserve_exceeds_limit() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: Some(2.0),
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T12:00:00Z");
        // 0.8 + 0.8 = 1.6; 1.6 + 0.5 reserve = 2.1 > 2.0 -> pause.
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(0.8),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;
        insert_run(
            &pool,
            "worktree",
            Some("b"),
            Some(0.8),
            "2026-07-11T09:00:00Z",
            Some("2026-07-11T09:10:00Z"),
        )
        .await;

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Pause { .. }
        ));
    }

    #[tokio::test]
    async fn snapshot_of_an_unlimited_house_is_not_paused() {
        let pool = test_pool().await;
        let now = ts("2026-07-20T12:00:00Z");

        let snap = snapshot(&pool, now).await.unwrap();

        assert_eq!(snap.limit_usd, None);
        assert_eq!(snap.hourly_limit_usd, None);
        assert!(!snap.paused);
        assert_eq!(snap.reason, None);
        assert_eq!(snap.window_spend_usd, 0.0);
        assert_eq!(snap.hourly_spend_usd, 0.0);
    }

    #[tokio::test]
    async fn snapshot_over_budget_is_paused_with_a_reason() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: Some(2.0),
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T12:00:00Z");
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(1.8),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;

        let snap = snapshot(&pool, now).await.unwrap();

        assert_eq!(snap.limit_usd, Some(2.0));
        assert_eq!(snap.period, "monthly");
        assert!(snap.paused);
        assert!(snap.reason.is_some_and(|reason| !reason.is_empty()));
        assert!(snap.window_spend_usd > 1.0);
    }

    #[tokio::test]
    async fn allows_when_under_limit_with_reserve_headroom() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: Some(2.0),
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T12:00:00Z");
        // 1.0 + 0.5 reserve = 1.5 <= 2.0 -> allow.
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(1.0),
            "2026-07-10T09:00:00Z",
            Some("2026-07-10T09:10:00Z"),
        )
        .await;

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Allow
        ));
    }

    #[tokio::test]
    async fn pauses_when_hourly_spend_exceeds_hourly_limit() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: Some(1.0),
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T12:00:00Z");
        // 0.7 in the last hour + 0.5 reserve = 1.2 > 1.0 hourly limit -> pause (window limit is None).
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(0.7),
            "2026-07-20T11:30:00Z",
            Some("2026-07-20T11:40:00Z"),
        )
        .await;

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Pause { .. }
        ));
    }

    /// A caller that can park and come back — a job, as opposed to a single run — needs to know
    /// which of the two limits stopped it. The hourly brake reopens by itself within the hour; the
    /// window ceiling does not reopen until the period rolls over, which for the default monthly
    /// window is weeks away. Waiting out the first is patience; waiting out the second is a hang.
    #[tokio::test]
    async fn the_hourly_brake_reopens_by_itself_and_the_window_ceiling_does_not() {
        let pool = test_pool().await;
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: None,
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: Some(1.0),
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();
        let now = ts("2026-07-20T12:00:00Z");
        insert_run(
            &pool,
            "worktree",
            Some("a"),
            Some(0.7),
            "2026-07-20T11:30:00Z",
            Some("2026-07-20T11:40:00Z"),
        )
        .await;

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Pause {
                kind: PauseKind::Transient,
                ..
            }
        ));

        // Same spend, now measured against a window ceiling instead of the hourly brake.
        set_budget_config(
            &pool,
            &BudgetConfig {
                limit_usd: Some(1.0),
                period: BudgetPeriod::Monthly,
                hourly_limit_usd: None,
                per_run_reserve_usd: 0.5,
                time_cost_per_hour_usd: 3.0,
            },
        )
        .await
        .unwrap();

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Pause {
                kind: PauseKind::Window,
                ..
            }
        ));
    }

    /// A budget that cannot be read says nothing about how much has been spent. Reporting it as the
    /// window ceiling would end a job outright over a read that may well succeed on the next tick.
    #[tokio::test]
    async fn an_unreadable_budget_is_transient_rather_than_a_spent_window() {
        let pool = test_pool().await;
        sqlx::query("DELETE FROM autopilot_global")
            .execute(&pool)
            .await
            .unwrap();

        assert!(matches!(
            budget_permits_new_run(&pool, ts("2026-07-20T12:00:00Z")).await,
            BudgetDecision::Pause {
                kind: PauseKind::Transient,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn pauses_fail_safe_when_config_row_missing() {
        let pool = test_pool().await;
        sqlx::query("DELETE FROM autopilot_global")
            .execute(&pool)
            .await
            .unwrap();
        let now = ts("2026-07-20T12:00:00Z");

        assert!(matches!(
            budget_permits_new_run(&pool, now).await,
            BudgetDecision::Pause { .. }
        ));
    }

    async fn insert_verdict(pool: &SqlitePool, run_id: i64, cost_usd: f64, created_at: &str) {
        sqlx::query(
            "INSERT INTO judge_verdicts
             (run_id, tool_name, tool_input_digest, action_class, classifier_decision, judge,
              model, questions_version, final_decision, cost_usd, created_at)
             VALUES (?, 'Bash', 'd', 'unrecognized', 'pending_approval', 'observe', 'jev-latest',
                     1, 'pending_approval', ?, ?)",
        )
        .bind(run_id)
        .bind(cost_usd)
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Spec A D12: the judge's cost reaches all four spend readers, observation included, and the
    /// run's own cost is never touched — `runs.cost_usd` is overwritten at termination, and NULL
    /// there means "approximate from the time", which a judge's cents would hide.
    #[tokio::test]
    async fn the_judge_is_counted_apart_and_never_in_the_run_row() {
        let pool = test_pool().await;
        let now: DateTime<Utc> = "2026-09-27T12:00:00Z".parse().unwrap();
        // `runs.job_id` references `jobs(id)` and the pool runs with foreign keys on.
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, prompt, status, max_items, gate_each, review, created_at)
             VALUES (3, 'p', 'C:/work/repo', 'x', 'running', 5, 1, 1, '2026-09-27T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, project_id, job_id, prompt, status, mode, cost_usd, created_at, completed_at)
             VALUES (7, 'p', 3, 'x', 'completed', 'worktree', 1.0, '2026-09-27T11:30:00+00:00', '2026-09-27T11:40:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        insert_verdict(&pool, 7, 0.25, "2026-09-27T11:35:00+00:00").await;

        assert!((window_spend(&pool, now).await.unwrap() - 1.25).abs() < 1e-9);
        assert!((hourly_spend(&pool, now).await.unwrap() - 1.25).abs() < 1e-9);
        assert!((job_spend(&pool, 3, now).await.unwrap() - 1.25).abs() < 1e-9);
        let since = now - chrono::Duration::days(1);
        assert!((project_spend(&pool, "p", since, now).await.unwrap().usd - 1.25).abs() < 1e-9);
        let run_cost: f64 = sqlx::query_scalar("SELECT cost_usd FROM runs WHERE id = 7")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(run_cost, 1.0);
    }

    /// Spec B D13: the resolver's cost reaches the same four readers, apart from the run's own.
    #[tokio::test]
    async fn the_resolver_is_counted_with_the_judge() {
        let pool = test_pool().await;
        let now: DateTime<Utc> = "2026-09-27T12:00:00Z".parse().unwrap();
        // `runs.job_id` references `jobs(id)` and the pool runs with foreign keys on.
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, prompt, status, max_items, gate_each, review, created_at)
             VALUES (4, 'p', 'C:/work/repo', 'x', 'running', 5, 1, 1, '2026-09-27T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, project_id, job_id, prompt, status, mode, cost_usd, created_at, completed_at)
             VALUES (8, 'p', 4, 'x', 'completed', 'worktree', 1.0, '2026-09-27T11:30:00+00:00', '2026-09-27T11:40:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO judge_resolutions (run_id, lineage_root_id, event, tool_input_digest,
                                            default_outcome, final_outcome, cost_usd, created_at)
             VALUES (8, 8, 'park', 'd', 'park', 'park', 0.5, '2026-09-27T11:35:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!((window_spend(&pool, now).await.unwrap() - 1.5).abs() < 1e-9);
        assert!((hourly_spend(&pool, now).await.unwrap() - 1.5).abs() < 1e-9);
        assert!((job_spend(&pool, 4, now).await.unwrap() - 1.5).abs() < 1e-9);
        let since = now - chrono::Duration::days(1);
        assert!((project_spend(&pool, "p", since, now).await.unwrap().usd - 1.5).abs() < 1e-9);
        // Each scope on its own, so a JOIN that matched nothing cannot hide behind the run's 1.0.
        for scope in [
            JudgeSpendScope::All,
            JudgeSpendScope::Project("p"),
            JudgeSpendScope::Job(4),
        ] {
            assert!((judge_spend(&pool, None, None, scope).await.unwrap() - 0.5).abs() < 1e-9);
        }
        assert_eq!(
            judge_spend(&pool, None, None, JudgeSpendScope::Job(99))
                .await
                .unwrap(),
            0.0
        );
    }
}
