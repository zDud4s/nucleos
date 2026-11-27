//! The analytics routes (`/analytics`, `/analytics/quota`, `/projects/{id}/analytics`): parse
//! `days`, refuse anything but 7/30/90, and hand the window to `crate::analytics`.
//!
//! Development time (spec analytics-devtime §5.3) beside them: `/analytics/devtime` and
//! `/analytics/devtime/findings`, each also under `/projects/{id}/…`, and the global
//! `POST /analytics/devtime/findings/{key}/mark`, handed to `crate::analytics::devtime`, and
//! `POST /analytics/devtime/prices/refresh`, the "refresh prices" button, handed to
//! `crate::price_refresh`.

use axum::response::Response;

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/analytics", get(get_analytics))
        .route("/analytics/quota", get(get_analytics_quota))
        .route("/projects/{id}/analytics", get(get_project_analytics))
        .route("/analytics/devtime", get(get_devtime))
        .route("/analytics/devtime/findings", get(get_devtime_findings))
        .route(
            "/analytics/devtime/findings/{key}/mark",
            post(post_devtime_mark),
        )
        .route(
            "/analytics/devtime/prices/refresh",
            post(post_devtime_prices_refresh),
        )
        .route("/analytics/devtime/actions", get(get_devtime_actions))
        .route(
            "/analytics/devtime/actions/shadow",
            get(get_devtime_actions_shadow),
        )
        .route(
            "/analytics/devtime/actions/shadow/{id}/verdict",
            post(post_devtime_shadow_verdict),
        )
        .route(
            "/analytics/devtime/actions/{action}/{rule}/promote",
            post(post_devtime_action_promote),
        )
        .route("/projects/{id}/analytics/devtime", get(get_project_devtime))
        .route(
            "/projects/{id}/analytics/devtime/findings",
            get(get_project_devtime_findings),
        )
        .route(
            "/projects/{id}/analytics/devtime/summary",
            get(get_project_devtime_summary),
        )
}

/// `days` read as text, so `days=abc` gets this module's 400 and not the extractor's.
#[derive(Debug, Deserialize)]
pub(super) struct DaysQuery {
    days: Option<String>,
    /// One machine's id: narrows the figures to it. Absent is every machine.
    machine: Option<String>,
}

impl DaysQuery {
    /// The machine to narrow to; an empty or blank value is no filter, never an id of `""`.
    fn machine(&self) -> Option<&str> {
        self.machine
            .as_deref()
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
    }
}

pub(super) type Refusal = (StatusCode, &'static str);

const BAD_DAYS: Refusal = (StatusCode::BAD_REQUEST, "days must be 7, 30 or 90");

/// No clamp, unlike `/readings`: an unexpected window here is a client bug, and clamping it would
/// hide it (spec §4.1).
pub(super) fn window_of(
    query: &DaysQuery,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<crate::analytics::Window, Refusal> {
    let days = match query.days.as_deref() {
        None => crate::analytics::DEFAULT_DAYS,
        Some(raw) => raw.parse::<i64>().map_err(|_| BAD_DAYS)?,
    };
    crate::analytics::Window::new(days, now).ok_or(BAD_DAYS)
}

pub(super) fn failed(error: sqlx::Error, what: &'static str) -> Refusal {
    tracing::warn!(%error, "{what} failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "analytics failed")
}

/// A 404 for a project not on the roster (shared by the F1, F2 and pipeline project routes) —
/// unlike `/readings`, whose panel lives inside a project page that already exists; these routes
/// are reachable by URL alone.
pub(super) async fn known_project(
    state: &AppState,
    id: &str,
    what: &'static str,
) -> Result<(), Refusal> {
    // Same query as `common::project_is_on_the_roster`, repeated on purpose: these routes answer a
    // plain-text 404 body, and that helper answers a JSON refusal.
    let known: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM autopilot_state WHERE project_id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|error| failed(error, what))?;
    known
        .map(|_| ())
        .ok_or((StatusCode::NOT_FOUND, "no such project"))
}

pub(super) async fn get_analytics(
    State(state): State<AppState>,
    Query(query): Query<DaysQuery>,
) -> Result<Json<crate::analytics::Analytics>, Refusal> {
    let now = chrono::Utc::now();
    let window = window_of(&query, now)?;
    crate::analytics::report(
        &state.pool,
        crate::analytics::Scope::Global,
        window,
        now,
        query.machine(),
    )
    .await
    .map(Json)
    .map_err(|error| failed(error, "analytics"))
}

pub(super) async fn get_project_analytics(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DaysQuery>,
) -> Result<Json<crate::analytics::Analytics>, Refusal> {
    let now = chrono::Utc::now();
    let window = window_of(&query, now)?;
    known_project(&state, &id, "project analytics").await?;
    crate::analytics::report(
        &state.pool,
        crate::analytics::Scope::Project(&id),
        window,
        now,
        query.machine(),
    )
    .await
    .map(Json)
    .map_err(|error| failed(error, "project analytics"))
}

pub(super) async fn get_analytics_quota(
    State(state): State<AppState>,
    Query(query): Query<DaysQuery>,
) -> Result<Json<crate::analytics::QuotaAnalytics>, Refusal> {
    let window = window_of(&query, chrono::Utc::now())?;
    crate::analytics::quota_history(&state.pool, window, query.machine())
        .await
        .map(Json)
        .map_err(|error| failed(error, "quota analytics"))
}

/* ------------------------------------------------------------- devtime -- */

const DEFAULT_FINDINGS: i64 = 50;
const MAX_FINDINGS: i64 = 200;

/// The JSON refusals of the findings routes (`{"error": code}`), beside F1's plain-text ones.
fn refuse(status: StatusCode, code: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": code }))).into_response()
}

/// The window first, then the roster — F1's order, so a bad `days` is a 400 for any project.
async fn devtime(
    state: &AppState,
    scope: crate::analytics::Scope<'_>,
    query: &DaysQuery,
) -> Result<Json<crate::analytics::devtime::DevtimeOverview>, Refusal> {
    let now = chrono::Utc::now();
    let window = window_of(query, now)?;
    if let crate::analytics::Scope::Project(id) = scope {
        known_project(state, id, "devtime analytics").await?;
    }
    // Re-read per request, so a price refresh (or a hand edit of the file) needs no restart
    // (spec §4.4).
    let models = crate::config::models_config_now();
    let (rules, _) = devtime_rules();
    let mut overview = crate::analytics::devtime::devtime_overview(
        &state.pool,
        &models,
        &rules,
        scope,
        window,
        now,
        query.machine(),
    )
    .await
    .map_err(|error| failed(error, "devtime analytics"))?;
    // A model with no price may be one the vendors listed since the last refresh: this starts one
    // in the background (when allowed) and the next view reads its prices.
    crate::price_refresh::note_unpriced(
        &overview.tokens.unpriced_models,
        models.auto_refresh_prices,
        now,
    );
    overview.tokens.price_refresh = crate::price_refresh::last_status();
    Ok(Json(overview))
}

pub(super) async fn get_devtime(
    State(state): State<AppState>,
    Query(query): Query<DaysQuery>,
) -> Result<Json<crate::analytics::devtime::DevtimeOverview>, Refusal> {
    devtime(&state, crate::analytics::Scope::Global, &query).await
}

pub(super) async fn get_project_devtime(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DaysQuery>,
) -> Result<Json<crate::analytics::devtime::DevtimeOverview>, Refusal> {
    devtime(&state, crate::analytics::Scope::Project(&id), &query).await
}

/// Every parameter read as text, so a bad value is this module's 400, not the extractor's.
#[derive(Debug, Deserialize)]
pub(super) struct FindingsParams {
    days: Option<String>,
    rule_id: Option<String>,
    order: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
    machine: Option<String>,
}

async fn devtime_findings(
    state: &AppState,
    scope: crate::analytics::Scope<'_>,
    params: FindingsParams,
) -> Result<Json<crate::analytics::devtime::DevtimeFindings>, Response> {
    use crate::devtime::store::FindingOrder;
    let now = chrono::Utc::now();
    let days = DaysQuery {
        days: params.days,
        machine: params.machine,
    };
    let window = window_of(&days, now).map_err(IntoResponse::into_response)?;
    let order = match params.order.as_deref() {
        None | Some("cost") => FindingOrder::Cost,
        Some("recent") => FindingOrder::Recent,
        Some(_) => return Err(refuse(StatusCode::BAD_REQUEST, "bad_order")),
    };
    let limit = match params.limit.as_deref() {
        None => DEFAULT_FINDINGS,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=MAX_FINDINGS).contains(&n) => n,
            _ => return Err(refuse(StatusCode::BAD_REQUEST, "bad_limit")),
        },
    };
    // A cursor is bound to the order it was issued under: one from `cost` is refused by `recent`.
    let cursor = match params.cursor.as_deref() {
        None => None,
        Some(raw) => Some(
            crate::analytics::devtime::decode_cursor(raw, order)
                .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "bad_cursor"))?,
        ),
    };
    if let crate::analytics::Scope::Project(id) = scope {
        known_project(state, id, "devtime findings")
            .await
            .map_err(IntoResponse::into_response)?;
    }
    let (rules, source) = devtime_rules();
    let query = crate::analytics::devtime::FindingsQuery {
        rule_id: params.rule_id.as_deref(),
        order,
        limit,
        cursor,
    };
    crate::analytics::devtime::devtime_findings(
        &state.pool,
        &rules,
        source,
        scope,
        window,
        now,
        &query,
        days.machine(),
    )
    .await
    .map(Json)
    .map_err(|error| failed(error, "devtime findings").into_response())
}

/// The precision thresholds from the `devtime` document, and where they came from. Read per request
/// from the settings snapshot, so a write through the settings door applies without a restart.
/// (Ingestion still runs on the startup copy.) With no document, or one that cannot be read, the
/// defaults, labelled as such so the page can say so.
fn devtime_rules() -> (
    crate::config::DevtimeRulesConfig,
    crate::config::ThresholdsSource,
) {
    match crate::settings::get_opt::<crate::config::DevtimeConfig>(&crate::settings::Scope::Machine)
    {
        Some(doc) => (doc.rules.clone(), crate::config::ThresholdsSource::File),
        None => (Default::default(), crate::config::ThresholdsSource::Default),
    }
}

pub(super) async fn get_devtime_findings(
    State(state): State<AppState>,
    Query(params): Query<FindingsParams>,
) -> Result<Json<crate::analytics::devtime::DevtimeFindings>, Response> {
    devtime_findings(&state, crate::analytics::Scope::Global, params).await
}

pub(super) async fn get_project_devtime_findings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<FindingsParams>,
) -> Result<Json<crate::analytics::devtime::DevtimeFindings>, Response> {
    devtime_findings(&state, crate::analytics::Scope::Project(&id), params).await
}

#[derive(Debug, Deserialize)]
pub(super) struct MarkBody {
    verdict: String,
    #[serde(default)]
    cause: Option<String>,
}

/// The "refresh prices" button: refreshes now, whatever `auto_refresh_prices` says, and answers
/// with how it went. 200 even when it failed — a vendor page that is down is the status's news, not
/// a broken request — so the page shows `problems` rather than a generic error.
pub(super) async fn post_devtime_prices_refresh() -> Json<crate::price_refresh::PriceRefreshStatus>
{
    Json(crate::price_refresh::refresh_now(chrono::Utc::now()).await)
}

/// Global: a finding's key names it in every project, so there is no per-project variant
/// (spec §5.3). `?days=` only chooses the window the returned rule precision is computed over (the
/// list's).
pub(super) async fn post_devtime_mark(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(query): Query<DaysQuery>,
    Json(body): Json<MarkBody>,
) -> Result<Json<crate::analytics::devtime::MarkOutcome>, Response> {
    use crate::devtime::precision::MarkError;
    let window = window_of(&query, chrono::Utc::now()).map_err(IntoResponse::into_response)?;
    let (rules, _) = devtime_rules();
    let verdict = body.verdict.as_str();
    let cause = body.cause.as_deref();
    crate::analytics::devtime::mark_finding(&state.pool, &rules, window, &key, verdict, cause)
        .await
        .map(Json)
        .map_err(|error| match error {
            MarkError::BadVerdict => refuse(StatusCode::BAD_REQUEST, "bad_verdict"),
            MarkError::BadCause => refuse(StatusCode::BAD_REQUEST, "bad_cause"),
            MarkError::UnknownFinding => refuse(StatusCode::NOT_FOUND, "unknown_finding"),
            // Generic, no SQL echoed (spec §6.8).
            MarkError::Db(error) => failed(error, "devtime mark").into_response(),
        })
}

/* ------------------------------------------------------ devtime actions -- */

/// Every parameter read as text, so a bad value is this module's 400, not the extractor's. There is
/// no `days` here: the shadow list and the promotion report are not windowed by the page's range.
#[derive(Debug, Deserialize)]
pub(super) struct ShadowParams {
    action: Option<String>,
    rule: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ShadowVerdictBody {
    verdict: String,
}

/// The whole devtime config (actions block included), read like [`devtime_rules`]: from the
/// settings snapshot, the defaults when no document is stored.
fn devtime_full_config() -> crate::config::DevtimeConfig {
    (*crate::settings::get::<crate::config::DevtimeConfig>(&crate::settings::Scope::Machine))
        .clone()
}

fn action_refusal(error: crate::analytics::devtime::ActionError) -> Response {
    use crate::analytics::devtime::ActionError;
    match error {
        ActionError::BadAction => refuse(StatusCode::BAD_REQUEST, "bad_action"),
        ActionError::BadVerdict => refuse(StatusCode::BAD_REQUEST, "bad_verdict"),
        ActionError::UnknownRule => refuse(StatusCode::NOT_FOUND, "unknown_rule"),
        ActionError::UnknownShadow => refuse(StatusCode::NOT_FOUND, "unknown_shadow"),
        ActionError::NotReady => refuse(StatusCode::CONFLICT, "not_ready"),
        // Generic, no SQL echoed (spec §6.8).
        ActionError::Db(error) => failed(error, "devtime actions").into_response(),
    }
}

/// `{ "pairs": [...] }`: every configured `(action, rule)` pair with its mode and promotion report
/// (contract: the module docs of `analytics/devtime/actions.rs`). 200 with a zeroed report for a
/// pair without rows.
pub(super) async fn get_devtime_actions(
    State(state): State<AppState>,
) -> Result<Json<crate::analytics::devtime::ActionPairs>, Response> {
    let cfg = devtime_full_config();
    let now_ms = chrono::Utc::now().timestamp_millis();
    crate::analytics::devtime::action_pairs(&state.pool, &cfg, now_ms)
        .await
        .map(Json)
        .map_err(|error| failed(error, "devtime actions").into_response())
}

/// `{ items, next_cursor }`: what the system would have said, closed fields only. Refusals
/// `bad_action`, `bad_limit` (1..=200, default 50) and `bad_cursor` as `{"error": code}`, 400.
pub(super) async fn get_devtime_actions_shadow(
    State(state): State<AppState>,
    Query(params): Query<ShadowParams>,
) -> Result<Json<crate::analytics::devtime::ShadowPage>, Response> {
    let limit = match params.limit.as_deref() {
        None => DEFAULT_FINDINGS,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=MAX_FINDINGS).contains(&n) => n,
            _ => return Err(refuse(StatusCode::BAD_REQUEST, "bad_limit")),
        },
    };
    let cursor = match params.cursor.as_deref() {
        None => None,
        Some(raw) => Some(
            crate::analytics::devtime::decode_shadow_cursor(raw)
                .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "bad_cursor"))?,
        ),
    };
    let query = crate::analytics::devtime::ShadowQuery {
        action: params.action.as_deref(),
        rule_id: params.rule.as_deref(),
        limit,
        cursor,
    };
    crate::analytics::devtime::shadow_list(&state.pool, &query)
        .await
        .map(Json)
        .map_err(action_refusal)
}

/// The owner's `useful` / `noise` mark on one shadow decision; answers the updated item. 400
/// `bad_verdict`, 404 `unknown_shadow`.
pub(super) async fn post_devtime_shadow_verdict(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ShadowVerdictBody>,
) -> Result<Json<crate::analytics::devtime::ShadowItem>, Response> {
    crate::analytics::devtime::mark_shadow(&state.pool, id, &body.verdict)
        .await
        .map(Json)
        .map_err(action_refusal)
}

/// D2, manual: promotes a pair to `live` as `owner`. 400 `bad_action`, 404 `unknown_rule`, 409
/// `not_ready` (nothing written); answers the pair.
pub(super) async fn post_devtime_action_promote(
    State(state): State<AppState>,
    Path((action, rule)): Path<(String, String)>,
) -> Result<Json<crate::analytics::devtime::ActionPair>, Response> {
    let cfg = devtime_full_config();
    let now_ms = chrono::Utc::now().timestamp_millis();
    crate::analytics::devtime::promote_pair(&state.pool, &cfg, &action, &rule, now_ms)
        .await
        .map(Json)
        .map_err(action_refusal)
}

/* ------------------------------------------------------ devtime summary -- */

/// Findings read to build the summary, heaviest first: what falls past the cap is the lightest tail.
const SUMMARY_SCAN: i64 = 200;
/// Rules in the short summary (spec §6.3 asks for a short one).
const SUMMARY_RULES: usize = 3;
/// The window of the summary: the last week.
const SUMMARY_DAYS: i64 = 7;

/// One rule's row of the per-project summary: how many cases, how sure the rule is, the lever and
/// one example to open. No minutes: `cost_ms` is a sort weight and is never summed (spec §6.7).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct LeakSummary {
    rule_id: String,
    lever: String,
    cases: i64,
    /// `None` below the rule's `min_cases` ("few cases"), never a number.
    precision: Option<f64>,
    example_session_id: String,
    example_finding_key: String,
}

/// `leaks` plus `text`, the few lines an agent reads (empty when there is nothing to say, so the
/// caller appends nothing).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct DevtimeSummary {
    days: i64,
    leaks: Vec<LeakSummary>,
    text: String,
}

/// The rules with the most cases in the window, the heaviest finding of each as its example.
/// Findings the owner marked "not rework" are left out: telling an agent about them would repeat
/// the error the mark corrected.
async fn top_leaks(
    pool: &sqlx::SqlitePool,
    rules: &crate::config::DevtimeRulesConfig,
    project: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<DevtimeSummary> {
    use crate::devtime::store::FindingOrder;
    let window = crate::analytics::Window::new(SUMMARY_DAYS, now).expect("7 is an allowed window");
    let page = crate::analytics::devtime::devtime_findings(
        pool,
        rules,
        crate::config::ThresholdsSource::Default,
        crate::analytics::Scope::Project(project),
        window,
        now,
        &crate::analytics::devtime::FindingsQuery {
            rule_id: None,
            order: FindingOrder::Cost,
            limit: SUMMARY_SCAN,
            cursor: None,
        },
        None,
    )
    .await?;
    let mut by_rule: std::collections::BTreeMap<String, LeakSummary> = Default::default();
    for item in page.items.iter().filter(|item| {
        item.feedback
            .as_ref()
            .is_none_or(|mark| mark.verdict != "not_rework")
    }) {
        // Cost order: a rule's first finding is its heaviest and stays the example.
        by_rule
            .entry(item.rule_id.clone())
            .and_modify(|leak| leak.cases += item.count.max(1))
            .or_insert_with(|| LeakSummary {
                rule_id: item.rule_id.clone(),
                lever: item.lever.clone(),
                cases: item.count.max(1),
                precision: item.rule.as_ref().and_then(|rule| rule.precision),
                example_session_id: item.session_id.clone(),
                example_finding_key: item.finding_key.clone(),
            });
    }
    let mut leaks: Vec<LeakSummary> = by_rule.into_values().collect();
    leaks.sort_by(|a, b| {
        b.cases
            .cmp(&a.cases)
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    leaks.truncate(SUMMARY_RULES);
    let text = render_leaks(&leaks);
    Ok(DevtimeSummary {
        days: SUMMARY_DAYS,
        leaks,
        text,
    })
}

fn render_leaks(leaks: &[LeakSummary]) -> String {
    if leaks.is_empty() {
        return String::new();
    }
    let mut out = String::from("Recurring rework in this project's recent Claude Code sessions:\n");
    for leak in leaks {
        let precision = leak
            .precision
            .map_or_else(|| "few cases".to_string(), |p| format!("{:.0}%", p * 100.0));
        out.push_str(&format!(
            "- {} ({} cases, precision {precision}): lever {}; e.g. session {}\n",
            leak.rule_id, leak.cases, leak.lever, leak.example_session_id
        ));
    }
    out
}

/// `GET /projects/{id}/analytics/devtime/summary`: the short top-leaks summary an app chat or the
/// SessionStart hook hands the agent (spec §6.3). 404 for a project off the roster.
pub(super) async fn get_project_devtime_summary(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DevtimeSummary>, Refusal> {
    known_project(&state, &id, "devtime summary").await?;
    let (rules, _) = devtime_rules();
    top_leaks(&state.pool, &rules, &id, chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|error| failed(error, "devtime summary"))
}

#[cfg(test)]
mod tests {
    use super::devtime_rules;
    use crate::config::{DevtimeThresholdsConfig, ThresholdsSource};
    use crate::project::rules::testing::Home;
    use crate::settings::{self, Scope};
    use serde_json::json;

    /// What the `devtime` document stores; the default and the stale file both say something else.
    const STORED_BURST: u32 = 17;
    const STALE_FILE_BURST: u32 = 8;

    /// Stores the `devtime` document. `Home::new()` comes first in each test: it owns the global
    /// snapshot.
    async fn store_the_document() {
        let state = super::super::tests::test_state().await;
        settings::put(
            &state.pool,
            &Scope::Machine,
            "devtime",
            &json!({"rules": {"thresholds": {"d3_search_burst": STORED_BURST}}}),
            "test",
            None,
        )
        .await
        .expect("devtime is a registered document");
    }

    /// As the importer leaves the machine: `devtime.yaml` is gone (renamed to
    /// `devtime.yaml.imported`) and the document is the configuration.
    #[tokio::test]
    async fn devtime_rules_read_the_document_with_no_file_on_disk() {
        let _home = Home::new();
        store_the_document().await;
        assert_ne!(
            DevtimeThresholdsConfig::default().d3_search_burst,
            STORED_BURST
        );

        let (rules, source) = devtime_rules();

        assert_eq!(rules.thresholds.d3_search_burst, STORED_BURST);
        assert_ne!(
            source,
            ThresholdsSource::Default,
            "the page must not label a stored document as the defaults"
        );
    }

    /// A file the importer did not rename (or one written after it ran) says nothing once there is a
    /// document: the file parses, so only reading the document gives the stored value.
    #[tokio::test]
    async fn devtime_rules_ignore_a_stale_file_when_there_is_a_document() {
        let home = Home::new();
        store_the_document().await;
        std::fs::write(
            home.path().join(crate::machine_config::DEVTIME_FILE),
            format!("rules:\n  thresholds:\n    d3_search_burst: {STALE_FILE_BURST}\n"),
        )
        .unwrap();

        let (rules, _) = devtime_rules();

        assert_eq!(rules.thresholds.d3_search_burst, STORED_BURST);
    }

    #[tokio::test]
    async fn top_leaks_group_by_rule_skip_not_rework_and_stay_in_the_project() {
        // Inline: `devtime::store::fixture` is cfg(test) of another crate, so not visible from here.
        async fn finding(
            pool: &sqlx::SqlitePool,
            key: &str,
            project: &str,
            rule: &str,
            at: &str,
            cost_ms: i64,
        ) {
            sqlx::query(
                "INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id,
                     rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
                     cost_ms, count, rules_version, parser_version)
                 VALUES (?, ?, 's1', 'session', ?, 1, 'base', 'rework', 'spec_gap', 'inferred',
                         'main', ?, ?, ?, 1, 'v1', 1)",
            )
            .bind(key)
            .bind(project)
            .bind(rule)
            .bind(at)
            .bind(at)
            .bind(cost_ms)
            .execute(pool)
            .await
            .unwrap();
        }
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-17T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let at = "2026-10-15T09:00:00.000Z";
        finding(&pool, "k1", "alpha", "A1", at, 10).await;
        finding(&pool, "k2", "alpha", "A1", at, 30).await;
        finding(&pool, "k3", "alpha", "A1", at, 5).await;
        finding(&pool, "k4", "beta", "A1", at, 99).await;
        crate::devtime::precision::mark_case(&pool, "k3", "not_rework", None)
            .await
            .unwrap();

        let summary = super::top_leaks(&pool, &Default::default(), "alpha", now)
            .await
            .unwrap();

        assert_eq!(summary.leaks.len(), 1);
        assert_eq!(
            summary.leaks[0].cases, 2,
            "k3 is marked, k4 is another project"
        );
        assert_eq!(summary.leaks[0].example_finding_key, "k2", "the heaviest");
        assert!(summary.text.contains("A1") && summary.text.contains("2 cases"));
        let none = super::top_leaks(&pool, &Default::default(), "gamma", now)
            .await
            .unwrap();
        assert_eq!(none.text, "", "nothing to say, nothing to append");
    }

    /// `ThresholdsSource`'s own default is `File`, which the page shows no note for: no document has
    /// to be labelled by name, or the "Using default thresholds" note never appears.
    #[test]
    fn devtime_rules_with_no_document_are_labelled_the_defaults() {
        let _home = Home::new();

        let (rules, source) = devtime_rules();

        assert_eq!(
            rules.thresholds.d3_search_burst,
            DevtimeThresholdsConfig::default().d3_search_burst
        );
        assert_eq!(source, ThresholdsSource::Default);
    }
}
