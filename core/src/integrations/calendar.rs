//! The calendar pillar's domain: the events themselves, and the one question they answer.
//!
//! Owns every statement touching `calendar_events` and `calendar_exceptions`, the `/calendar/*`
//! handlers, [`busy_at`] ("may this person be interrupted right now") and [`next_free_slot`].
//! Recurrence expansion is pure and lives in `recurrence.rs`.
//!
//! **This is not a brake.** It governs a *notification*, so every read here fails OPEN: an
//! unreadable calendar means "not busy" and the notification goes out. See [`busy_at`].
//!
//! It never touches a triage class: being busy makes someone unreachable, not a message less
//! important.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{
    DateTime, Datelike, Duration, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::recurrence::{self, Exception, Freq, Rule};
use crate::state::AppState;

/// How local wall-clock timestamps are stored and accepted. No offset, by design — the zone
/// travels in its own column so that a recurring time keeps its wall clock across a DST change.
pub const LOCAL_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

/// How far ahead [`next_free_slot`] looks before answering "no room".
const SLOT_SEARCH_DAYS: i64 = 14;

/// The granularity proposed slots snap to. Nobody wants a meeting proposed for 14:07.
const SLOT_ALIGNMENT_MINUTES: i64 = 15;

/// When the agent may propose work, which is NOT when you are busy (busy comes only from real
/// events). It bounds where a proposal may land and has no say in whether a notification goes out.
#[derive(Debug, Clone)]
pub struct WorkingHours {
    pub start: NaiveTime,
    pub end: NaiveTime,
    pub weekdays: Vec<Weekday>,
}

impl Default for WorkingHours {
    fn default() -> Self {
        Self {
            start: NaiveTime::from_hms_opt(9, 0, 0).expect("09:00 is a valid time"),
            end: NaiveTime::from_hms_opt(18, 0, 0).expect("18:00 is a valid time"),
            weekdays: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
        }
    }
}

/// The calendar's process-wide settings, resolved once at startup.
#[derive(Debug, Clone)]
pub struct CalendarRuntime {
    /// The zone an event is assumed to be in when the caller does not say.
    pub default_tz: Tz,
    pub working_hours: WorkingHours,
    /// Whether an `action`-class message may file a proposal asking for time.
    ///
    /// **Off by default**: it is the one part of the calendar that generates review work, and an
    /// unrequested backlog is what `wip.rs` exists to stop. Enable with `propose_time_for_actions: true`.
    pub propose_for_actions: bool,
}

impl Default for CalendarRuntime {
    fn default() -> Self {
        Self {
            default_tz: chrono_tz::UTC,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        }
    }
}

/// The zone this machine is set to, or UTC when it cannot be established.
///
/// Asked of the OS rather than defaulted to a name: a wrong default renders times off by a fixed
/// offset, which nobody traces back to an unset zone.
fn system_tz() -> Tz {
    match iana_time_zone::get_timezone() {
        Ok(name) => name.parse().unwrap_or_else(|_| {
            tracing::warn!(
                name,
                "calendar: the OS reported a zone chrono-tz does not know; using UTC"
            );
            chrono_tz::UTC
        }),
        Err(error) => {
            tracing::warn!(%error, "calendar: could not read the system time zone; using UTC");
            chrono_tz::UTC
        }
    }
}

fn parse_weekday(raw: &str) -> Option<Weekday> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mon" => Some(Weekday::Mon),
        "tue" => Some(Weekday::Tue),
        "wed" => Some(Weekday::Wed),
        "thu" => Some(Weekday::Thu),
        "fri" => Some(Weekday::Fri),
        "sat" => Some(Weekday::Sat),
        "sun" => Some(Weekday::Sun),
        _ => None,
    }
}

impl CalendarRuntime {
    pub fn from_config(config: &crate::config::CalendarConfig) -> Self {
        let default_tz = if config.default_tz.trim().is_empty() {
            system_tz()
        } else {
            config.default_tz.parse::<Tz>().unwrap_or_else(|_| {
                tracing::warn!(
                    configured = config.default_tz,
                    "calendar: unknown default_tz; falling back to the system zone"
                );
                system_tz()
            })
        };

        let defaults = WorkingHours::default();
        let start = NaiveTime::parse_from_str(&config.working_hours_start, "%H:%M")
            .unwrap_or(defaults.start);
        let end =
            NaiveTime::parse_from_str(&config.working_hours_end, "%H:%M").unwrap_or(defaults.end);
        let weekdays: Vec<Weekday> = config
            .working_weekdays
            .iter()
            .filter_map(|day| parse_weekday(day))
            .collect();

        Self {
            default_tz,
            propose_for_actions: config.propose_time_for_actions,
            working_hours: WorkingHours {
                // A window that ends before it starts would make every slot search fail silently.
                start: if start < end { start } else { defaults.start },
                end: if start < end { end } else { defaults.end },
                // An empty list is read as a mistake, not "every day": it would otherwise silently
                // disable proposals.
                weekdays: if weekdays.is_empty() {
                    defaults.weekdays
                } else {
                    weekdays
                },
            },
        }
    }
}

/// One occurrence, joined back to the event that produced it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EventOccurrence {
    pub event_id: i64,
    pub title: String,
    /// `human` or `proposal` — what the agent scheduled must stay distinguishable from what you did.
    pub source: String,
    /// The occurrence's original local start, which is the handle used to cancel or move it.
    pub occurrence_local: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
}

/// The longest event the calendar accepts: 31 days. chrono panics on overflow, so an unbounded
/// `duration_minutes` would crash the busy check on every notify.
pub const MAX_DURATION_MINUTES: i64 = 31 * 24 * 60;

/// The largest repeat interval accepted: 1000 units, i.e. ~2.7 years of daily or ~83 of monthly.
pub const MAX_INTERVAL: u32 = 1000;

/// Whether `minutes` is a duration the calendar will store.
pub fn duration_in_bounds(minutes: i64) -> bool {
    (1..=MAX_DURATION_MINUTES).contains(&minutes)
}

/// A stored row, before expansion.
struct StoredEvent {
    id: i64,
    title: String,
    source: String,
    rule: Rule,
}

/// The `calendar_events` row exactly as SQLite hands it over, before anything is trusted.
///
/// Recurrence columns become a [`Rule`] only after each is checked, so a bad row is dropped
/// rather than panicking the read.
#[derive(sqlx::FromRow)]
struct EventRow {
    id: i64,
    title: String,
    source: String,
    starts_at_local: String,
    tz: String,
    duration_minutes: i64,
    freq: Option<String>,
    interval_n: Option<i64>,
    byday: Option<String>,
    until_local: Option<String>,
    count_n: Option<i64>,
}

/// How a caller describes a repeat when creating an event.
///
/// A named struct so swapping `until` for `count` cannot still compile.
pub struct RecurrenceSpec<'a> {
    pub freq: &'a str,
    pub interval: u32,
    pub byday: Option<&'a str>,
    pub until_local: Option<NaiveDateTime>,
    pub count: Option<u32>,
}

fn parse_local(raw: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(raw, LOCAL_FORMAT).ok()
}

/// Reads every event and its exceptions.
///
/// Loads the whole table on purpose: a recurring rule cannot be filtered by start date in SQL
/// without expanding it first.
async fn load_events(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<StoredEvent>> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT id, title, source, starts_at_local, tz, duration_minutes,
                freq, interval_n, byday, until_local, count_n
           FROM calendar_events",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().filter_map(stored_event).collect())
}

/// Trusts one row, or drops it with a warning.
fn stored_event(row: EventRow) -> Option<StoredEvent> {
    let EventRow {
        id,
        title,
        source,
        starts_at_local,
        tz,
        duration_minutes,
        freq,
        interval_n,
        byday,
        until_local,
        count_n,
    } = row;
    // An unparseable row (e.g. a zone dropped by a tzdata update) is skipped, not fatal.
    let Some(starts_at_local) = parse_local(&starts_at_local) else {
        tracing::warn!(event_id = id, "calendar: unparseable local start, skipping");
        return None;
    };
    let Ok(tz) = tz.parse::<Tz>() else {
        tracing::warn!(event_id = id, tz, "calendar: unknown time zone, skipping");
        return None;
    };
    Some(StoredEvent {
        id,
        title,
        source,
        rule: Rule {
            starts_at_local,
            duration_minutes,
            tz,
            freq: freq.as_deref().and_then(Freq::parse),
            interval: u32::try_from(interval_n.unwrap_or(1)).unwrap_or(1),
            byday: byday
                .as_deref()
                .map(recurrence::parse_byday)
                .unwrap_or_default(),
            until_local: until_local.as_deref().and_then(parse_local),
            count: count_n.and_then(|count| u32::try_from(count).ok()),
        },
    })
}

async fn load_exceptions<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    event_id: i64,
) -> sqlx::Result<BTreeMap<NaiveDateTime, Exception>> {
    let rows: Vec<(String, String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT occurrence_local, kind, moved_to_local, moved_duration_minutes
           FROM calendar_exceptions WHERE event_id = ?",
    )
    .bind(event_id)
    .fetch_all(executor)
    .await?;

    Ok(rows
        .into_iter()
        .filter_map(|(occurrence_local, kind, moved_to_local, moved_duration)| {
            let occurrence_local = parse_local(&occurrence_local)?;
            let exception = match kind.as_str() {
                "cancelled" => Exception::Cancelled,
                "moved" => Exception::Moved {
                    to_local: parse_local(moved_to_local.as_deref()?)?,
                    duration_minutes: moved_duration?,
                },
                _ => return None,
            };
            Some((occurrence_local, exception))
        })
        .collect())
}

/// Every occurrence overlapping `[from, to)`, oldest first.
pub async fn occurrences(
    pool: &sqlx::SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<Vec<EventOccurrence>> {
    let events = load_events(pool).await?;
    let mut found = Vec::new();

    for event in events {
        let exceptions = load_exceptions(pool, event.id).await?;
        for occurrence in recurrence::expand(&event.rule, &exceptions, from, to) {
            found.push(EventOccurrence {
                event_id: event.id,
                title: event.title.clone(),
                source: event.source.clone(),
                occurrence_local: occurrence.occurrence_local.format(LOCAL_FORMAT).to_string(),
                starts_at: occurrence.start,
                ends_at: occurrence.end,
            });
        }
    }

    found.sort_by_key(|occurrence| occurrence.starts_at);
    Ok(found)
}

/// The recurrence word (`weekly`, ...) of each of `ids` that repeats; a one-off has no entry.
pub async fn recurrence_of(
    pool: &sqlx::SqlitePool,
    ids: &[i64],
) -> sqlx::Result<std::collections::HashMap<i64, String>> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, freq FROM calendar_events WHERE freq IS NOT NULL")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .filter(|(id, _)| ids.contains(id))
        .collect())
}

/// Whether an event is running at `at`.
///
/// **Fails open.** A read error answers `false` (not busy) and the caller notifies. This inverts
/// `budget.rs` and `wip.rs`, which guard unattended spending; here a database error must not
/// silently swallow a notification.
pub async fn busy_at(pool: &sqlx::SqlitePool, at: DateTime<Utc>) -> bool {
    // The one-second window only gathers candidates (it also catches an event starting just after
    // `at`), so each is then held to `start <= at < end`.
    match occurrences(pool, at, at + Duration::seconds(1)).await {
        Ok(found) => found
            .iter()
            .any(|occurrence| occurrence.starts_at <= at && at < occurrence.ends_at),
        Err(error) => {
            tracing::warn!(%error, "calendar: busy check failed, treating as free so the notification still goes out");
            false
        }
    }
}

fn within_working_hours(local: NaiveDateTime, hours: &WorkingHours, duration: i64) -> bool {
    hours.weekdays.contains(&local.weekday())
        && local.time() >= hours.start
        && (local + Duration::minutes(duration)).time() <= hours.end
        && (local + Duration::minutes(duration)).date() == local.date()
}

/// The earliest working-hours slot of `duration_minutes` with no event in it, at or after `after`.
///
/// Used only to propose; never to decide whether you are busy. `None` means the search horizon
/// had no room.
pub async fn next_free_slot(
    pool: &sqlx::SqlitePool,
    runtime: &CalendarRuntime,
    duration_minutes: i64,
    after: DateTime<Utc>,
) -> sqlx::Result<Option<NaiveDateTime>> {
    let tz = runtime.default_tz;
    let hours = &runtime.working_hours;
    let horizon = after + Duration::days(SLOT_SEARCH_DAYS);
    let busy = occurrences(pool, after, horizon).await?;

    let local_now = after.with_timezone(&tz).naive_local();
    // Snap forward so a proposal never lands at 14:07.
    let aligned_minute = ((local_now.time().hour() as i64 * 60 + local_now.time().minute() as i64)
        / SLOT_ALIGNMENT_MINUTES
        + 1)
        * SLOT_ALIGNMENT_MINUTES;
    let mut candidate = local_now
        .date()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time")
        + Duration::minutes(aligned_minute);

    let steps = SLOT_SEARCH_DAYS * 24 * 60 / SLOT_ALIGNMENT_MINUTES;
    for _ in 0..steps {
        if within_working_hours(candidate, hours, duration_minutes) {
            let Some(start) = tz
                .from_local_datetime(&candidate)
                .single()
                .map(|at| at.with_timezone(&Utc))
            else {
                candidate += Duration::minutes(SLOT_ALIGNMENT_MINUTES);
                continue;
            };
            let end = start + Duration::minutes(duration_minutes);
            let clashes = busy
                .iter()
                .any(|occurrence| occurrence.starts_at < end && occurrence.ends_at > start);
            if !clashes && start >= after {
                return Ok(Some(candidate));
            }
        }
        candidate += Duration::minutes(SLOT_ALIGNMENT_MINUTES);
    }

    Ok(None)
}

/// Inserts an event. `source` is `human` for something you created and `proposal` for something an
/// approved proposal did.
#[allow(clippy::too_many_arguments)]
pub async fn insert_event<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    title: &str,
    starts_at_local: NaiveDateTime,
    duration_minutes: i64,
    tz: Tz,
    source: &str,
    source_ref: Option<i64>,
    recurrence: Option<RecurrenceSpec<'_>>,
) -> sqlx::Result<i64> {
    let (freq, interval, byday, until, count) = match recurrence {
        Some(spec) => (
            Some(spec.freq),
            Some(i64::from(spec.interval)),
            spec.byday,
            spec.until_local
                .map(|until| until.format(LOCAL_FORMAT).to_string()),
            spec.count.map(i64::from),
        ),
        None => (None, None, None, None, None),
    };

    sqlx::query_scalar(
        "INSERT INTO calendar_events
             (starts_at_local, tz, duration_minutes, title, source, source_ref,
              freq, interval_n, byday, until_local, count_n, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(starts_at_local.format(LOCAL_FORMAT).to_string())
    .bind(tz.name())
    .bind(duration_minutes)
    .bind(title)
    .bind(source)
    .bind(source_ref)
    .bind(freq)
    .bind(interval)
    .bind(byday)
    .bind(until)
    .bind(count)
    .bind(Utc::now().to_rfc3339())
    .fetch_one(executor)
    .await
}

// ---------------------------------------------------------------------------------------------
// The `action` class's destination
// ---------------------------------------------------------------------------------------------

/// How long a block proposed for an `action` message lasts, absent anything better to go on.
///
/// Deliberately modest: the person can resize it when approving.
const PROPOSED_ACTION_MINUTES: i64 = 45;

/// How much of a subject line is carried into an event title.
const MAX_TITLE_CHARS: usize = 80;

/// Builds the title an `action` message's block would carry.
///
/// A subject is untrusted text, so it is bounded here. It reaches the database only after a human
/// approves the proposal.
fn title_for_action(subject: Option<&str>) -> String {
    let subject = subject.unwrap_or("").trim();
    if subject.is_empty() {
        return "follow up on a message".to_string();
    }
    let trimmed: String = subject.chars().take(MAX_TITLE_CHARS).collect();
    if trimmed.chars().count() < subject.chars().count() {
        format!("{}…", trimmed.trim_end())
    } else {
        trimmed
    }
}

/// Files a proposal to set time aside for an `action` message.
///
/// Returns the proposal id, or `None` when nothing was filed — the feature is off, this message
/// already has one waiting, or the next fortnight of working hours has no room.
pub async fn propose_time_for_action(
    state: &AppState,
    email_id: i64,
    subject: Option<&str>,
) -> sqlx::Result<Option<i64>> {
    if !state.calendar.propose_for_actions {
        return Ok(None);
    }
    if crate::proposals::calendar_proposal_pending_for(&state.pool, email_id).await? {
        return Ok(None);
    }

    let Some(slot) = next_free_slot(
        &state.pool,
        &state.calendar,
        PROPOSED_ACTION_MINUTES,
        Utc::now(),
    )
    .await?
    else {
        tracing::info!(
            email_id,
            "calendar: no free working slot in the next fortnight, so no time was proposed"
        );
        return Ok(None);
    };

    let id = crate::proposals::create_calendar_event(
        &state.pool,
        email_id,
        &title_for_action(subject),
        &slot.format(LOCAL_FORMAT).to_string(),
        PROPOSED_ACTION_MINUTES,
        state.calendar.default_tz.name(),
        "this message needs work but not a reply now, so time is set aside for it",
    )
    .await?;
    Ok(Some(id))
}

#[derive(Debug)]
pub enum DecisionError {
    NotFound,
    NotPending,
    Malformed,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for DecisionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// Approving a proposed block: the event and the decision commit together, or neither does.
///
/// One transaction with a compare-and-set on the proposal's status (as `contacts::approve_merge`):
/// of two racing decisions, one loses at the status check and rolls back.
pub async fn approve_proposed_event(
    pool: &sqlx::SqlitePool,
    proposal_id: i64,
) -> Result<i64, DecisionError> {
    let proposal = crate::proposals::get(pool, proposal_id)
        .await?
        .ok_or(DecisionError::NotFound)?;
    if proposal.kind != "calendar-event" || proposal.status != "pending" {
        return Err(DecisionError::NotPending);
    }

    let input: serde_json::Value = proposal
        .tool_input
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .ok_or(DecisionError::Malformed)?;
    let (Some(title), Some(starts_at_local), Some(duration), Some(tz)) = (
        input.get("title").and_then(|value| value.as_str()),
        input
            .get("starts_at_local")
            .and_then(|value| value.as_str())
            .and_then(parse_local),
        input
            .get("duration_minutes")
            .and_then(serde_json::Value::as_i64),
        input
            .get("tz")
            .and_then(|value| value.as_str())
            .and_then(|name| name.parse::<Tz>().ok()),
    ) else {
        return Err(DecisionError::Malformed);
    };
    if !duration_in_bounds(duration) {
        return Err(DecisionError::Malformed);
    }

    let at = Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    let event_id: i64 = sqlx::query_scalar(
        "INSERT INTO calendar_events
             (starts_at_local, tz, duration_minutes, title, source, source_ref, created_at)
         VALUES (?, ?, ?, ?, 'proposal', ?, ?)
         RETURNING id",
    )
    .bind(starts_at_local.format(LOCAL_FORMAT).to_string())
    .bind(tz.name())
    .bind(duration)
    .bind(title)
    .bind(proposal_id)
    .bind(&at)
    .fetch_one(&mut *transaction)
    .await?;

    if !crate::proposals::transition_in_transaction(
        &mut transaction,
        proposal_id,
        "approved",
        "approved by user",
        &at,
    )
    .await?
    {
        return Err(DecisionError::NotPending);
    }

    transaction.commit().await?;
    Ok(event_id)
}

/// Rejecting one leaves no trace on the calendar.
pub async fn reject_proposed_event(
    pool: &sqlx::SqlitePool,
    proposal_id: i64,
) -> Result<(), DecisionError> {
    let proposal = crate::proposals::get(pool, proposal_id)
        .await?
        .ok_or(DecisionError::NotFound)?;
    if proposal.kind != "calendar-event" || proposal.status != "pending" {
        return Err(DecisionError::NotPending);
    }
    if !crate::proposals::transition(pool, proposal_id, "rejected", "rejected by user").await? {
        return Err(DecisionError::NotPending);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct WindowQuery {
    from: String,
    to: String,
}

/// `GET /calendar/events?from=&to=` — the occurrences in a window, expanded.
pub async fn list_events(
    State(state): State<AppState>,
    Query(window): Query<WindowQuery>,
) -> impl IntoResponse {
    let (Ok(from), Ok(to)) = (
        DateTime::parse_from_rfc3339(&window.from),
        DateTime::parse_from_rfc3339(&window.to),
    ) else {
        return (StatusCode::BAD_REQUEST, "from and to must be RFC 3339").into_response();
    };

    match occurrences(
        &state.pool,
        from.with_timezone(&Utc),
        to.with_timezone(&Utc),
    )
    .await
    {
        Ok(found) => axum::Json(found).into_response(),
        Err(error) => db_error(error),
    }
}

#[derive(Deserialize)]
pub struct CreateEventRequest {
    title: String,
    starts_at_local: String,
    duration_minutes: i64,
    tz: Option<String>,
    freq: Option<String>,
    interval: Option<u32>,
    byday: Option<String>,
    until_local: Option<String>,
    count: Option<u32>,
}

/// A [`CreateEventRequest`] that passed every check, in the shape [`insert_event`] takes.
struct ValidEvent<'a> {
    title: &'a str,
    starts_at_local: NaiveDateTime,
    duration_minutes: i64,
    tz: Tz,
    recurrence: Option<RecurrenceSpec<'a>>,
}

/// The one set of rules for what may be stored, shared by creating and splitting. The error is the
/// body of the 400.
fn validate_event(
    request: &CreateEventRequest,
    default_tz: Tz,
) -> Result<ValidEvent<'_>, &'static str> {
    if request.title.trim().is_empty() {
        return Err("title must not be empty");
    }
    if request.duration_minutes <= 0 {
        return Err("duration_minutes must be positive");
    }
    if !duration_in_bounds(request.duration_minutes) {
        return Err("duration_minutes must be at most 31 days");
    }
    if request
        .interval
        .is_some_and(|interval| interval > MAX_INTERVAL)
    {
        return Err("interval must be at most 1000");
    }
    let Some(starts_at_local) = parse_local(&request.starts_at_local) else {
        return Err("starts_at_local must look like 2026-08-03T09:00:00");
    };
    let tz = match request.tz.as_deref() {
        None => default_tz,
        Some(raw) => raw.parse::<Tz>().map_err(|_| "unknown time zone")?,
    };

    // Both COUNT and UNTIL are refused rather than silently picking one.
    if request.count.is_some() && request.until_local.is_some() {
        return Err("a rule may carry count or until_local, not both");
    }

    let recurrence = match request.freq.as_deref() {
        None => None,
        Some(raw) => {
            if Freq::parse(raw).is_none() {
                return Err("freq must be daily, weekly or monthly");
            }
            let until = match request.until_local.as_deref() {
                None => None,
                Some(raw) => Some(parse_local(raw).ok_or("until_local is not a local timestamp")?),
            };
            Some(RecurrenceSpec {
                freq: raw,
                interval: request.interval.unwrap_or(1).max(1),
                byday: request.byday.as_deref(),
                until_local: until,
                count: request.count,
            })
        }
    };

    Ok(ValidEvent {
        title: request.title.trim(),
        starts_at_local,
        duration_minutes: request.duration_minutes,
        tz,
        recurrence,
    })
}

/// `POST /calendar/events`
pub async fn create_event(
    State(state): State<AppState>,
    axum::Json(request): axum::Json<CreateEventRequest>,
) -> impl IntoResponse {
    let event = match validate_event(&request, state.calendar.default_tz) {
        Ok(event) => event,
        Err(reason) => return (StatusCode::BAD_REQUEST, reason).into_response(),
    };

    match insert_event(
        &state.pool,
        event.title,
        event.starts_at_local,
        event.duration_minutes,
        event.tz,
        "human",
        None,
        event.recurrence,
    )
    .await
    {
        Ok(id) => (
            StatusCode::CREATED,
            axum::Json(serde_json::json!({ "id": id })),
        )
            .into_response(),
        Err(error) => db_error(error),
    }
}

/// `DELETE /calendar/events/{id}` — removes the whole series. Exceptions cascade.
pub async fn delete_event(State(state): State<AppState>, Path(id): Path<i64>) -> impl IntoResponse {
    match sqlx::query("DELETE FROM calendar_events WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
    {
        Ok(result) if result.rows_affected() == 0 => {
            (StatusCode::NOT_FOUND, "no such event").into_response()
        }
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => db_error(error),
    }
}

#[derive(Deserialize)]
pub struct OccurrenceRequest {
    occurrence_local: String,
    to_local: Option<String>,
    duration_minutes: Option<i64>,
}

/// `POST /calendar/events/{id}/cancel` — drops one occurrence, leaving the series intact.
pub async fn cancel_occurrence(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    axum::Json(request): axum::Json<OccurrenceRequest>,
) -> impl IntoResponse {
    let Some(occurrence) = parse_local(&request.occurrence_local) else {
        return (
            StatusCode::BAD_REQUEST,
            "occurrence_local is not a local timestamp",
        )
            .into_response();
    };
    upsert_exception(&state.pool, id, occurrence, "cancelled", None, None).await
}

/// `POST /calendar/events/{id}/move` — relocates one occurrence.
pub async fn move_occurrence(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    axum::Json(request): axum::Json<OccurrenceRequest>,
) -> impl IntoResponse {
    let Some(occurrence) = parse_local(&request.occurrence_local) else {
        return (
            StatusCode::BAD_REQUEST,
            "occurrence_local is not a local timestamp",
        )
            .into_response();
    };
    let Some(to_local) = request.to_local.as_deref().and_then(parse_local) else {
        return (
            StatusCode::BAD_REQUEST,
            "to_local is required to move an occurrence",
        )
            .into_response();
    };
    let duration = request.duration_minutes.unwrap_or(0);
    if duration <= 0 {
        return (
            StatusCode::BAD_REQUEST,
            "duration_minutes must be positive when moving an occurrence",
        )
            .into_response();
    }
    if !duration_in_bounds(duration) {
        return (
            StatusCode::BAD_REQUEST,
            "duration_minutes must be at most 31 days",
        )
            .into_response();
    }
    upsert_exception(
        &state.pool,
        id,
        occurrence,
        "moved",
        Some(to_local),
        Some(duration),
    )
    .await
}

async fn upsert_exception(
    pool: &sqlx::SqlitePool,
    event_id: i64,
    occurrence_local: NaiveDateTime,
    kind: &str,
    to_local: Option<NaiveDateTime>,
    duration_minutes: Option<i64>,
) -> axum::response::Response {
    let exists: Result<Option<i64>, _> =
        sqlx::query_scalar("SELECT id FROM calendar_events WHERE id = ?")
            .bind(event_id)
            .fetch_optional(pool)
            .await;
    match exists {
        Ok(None) => return (StatusCode::NOT_FOUND, "no such event").into_response(),
        Err(error) => return db_error(error),
        Ok(Some(_)) => {}
    }

    // Upsert keyed on the ORIGINAL local start, so moving an occurrence twice relocates it.
    let written = sqlx::query(
        "INSERT INTO calendar_exceptions
             (event_id, occurrence_local, kind, moved_to_local, moved_duration_minutes)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (event_id, occurrence_local) DO UPDATE SET
             kind = excluded.kind,
             moved_to_local = excluded.moved_to_local,
             moved_duration_minutes = excluded.moved_duration_minutes",
    )
    .bind(event_id)
    .bind(occurrence_local.format(LOCAL_FORMAT).to_string())
    .bind(kind)
    .bind(to_local.map(|at| at.format(LOCAL_FORMAT).to_string()))
    .bind(duration_minutes)
    .execute(pool)
    .await;

    match written {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => db_error(error),
    }
}

#[derive(Deserialize)]
pub struct SplitRequest {
    occurrence_local: String,
    title: Option<String>,
    starts_at_local: Option<String>,
    duration_minutes: Option<i64>,
    tz: Option<String>,
    freq: Option<String>,
    interval: Option<u32>,
    byday: Option<String>,
    until_local: Option<String>,
    count: Option<u32>,
}

/// Why a split was refused.
enum SplitError {
    NoSuchEvent,
    Invalid(&'static str),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for SplitError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// `POST /calendar/events/{id}/split` — changes one occurrence of a series and all that follow.
pub async fn split_event(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    axum::Json(request): axum::Json<SplitRequest>,
) -> impl IntoResponse {
    match split_series(&state.pool, id, request, state.calendar.default_tz).await {
        Ok(new_id) => (
            StatusCode::CREATED,
            axum::Json(serde_json::json!({ "id": new_id })),
        )
            .into_response(),
        Err(SplitError::NoSuchEvent) => (StatusCode::NOT_FOUND, "no such event").into_response(),
        Err(SplitError::Invalid(reason)) => (StatusCode::BAD_REQUEST, reason).into_response(),
        Err(SplitError::Database(error)) => db_error(error),
    }
}

/// Whether `at` is the original local start of an occurrence of `rule`.
fn is_occurrence(rule: &Rule, at: NaiveDateTime) -> bool {
    recurrence::original_starts(rule)
        .take_while(|start| *start <= at)
        .any(|start| start == at)
}

/// Ends the old series before `occurrence_local` and starts a new event there, in one transaction.
/// Returns the new event's id. Dropping the transaction on any early return rolls it back.
async fn split_series(
    pool: &sqlx::SqlitePool,
    id: i64,
    request: SplitRequest,
    default_tz: Tz,
) -> Result<i64, SplitError> {
    let Some(at) = parse_local(&request.occurrence_local) else {
        return Err(SplitError::Invalid(
            "occurrence_local is not a local timestamp",
        ));
    };
    // The write lock is taken up front, so what is checked here is still true when it is written.
    let mut tx = crate::storage::begin_write(pool).await?;

    let row: Option<EventRow> = sqlx::query_as(
        "SELECT id, title, source, starts_at_local, tz, duration_minutes,
                freq, interval_n, byday, until_local, count_n
           FROM calendar_events WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let row = row.ok_or(SplitError::NoSuchEvent)?;
    // The new event inherits the stored spelling of these, not a re-rendering of the parsed rule.
    let (freq, byday) = (row.freq.clone(), row.byday.clone());
    let Some(old) = stored_event(row) else {
        return Err(SplitError::Invalid("the stored event is unreadable"));
    };
    if old.rule.freq.is_none() {
        return Err(SplitError::Invalid("the event does not repeat"));
    }
    if !is_occurrence(&old.rule, at) {
        return Err(SplitError::Invalid(
            "occurrence_local is not an occurrence of this event",
        ));
    }
    let before = recurrence::original_starts(&old.rule)
        .take_while(|start| *start < at)
        .count();
    let source_ref: Option<i64> =
        sqlx::query_scalar("SELECT source_ref FROM calendar_events WHERE id = ?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;

    // An end the request names replaces the inherited one, whichever kind each is.
    let (until_local, count) = if request.until_local.is_some() || request.count.is_some() {
        (request.until_local, request.count)
    } else {
        (
            old.rule
                .until_local
                .map(|until| until.format(LOCAL_FORMAT).to_string()),
            old.rule
                .count
                .map(|count| count.saturating_sub(u32::try_from(before).unwrap_or(u32::MAX))),
        )
    };
    let merged = CreateEventRequest {
        title: request.title.unwrap_or(old.title),
        starts_at_local: request.starts_at_local.unwrap_or(request.occurrence_local),
        duration_minutes: request
            .duration_minutes
            .unwrap_or(old.rule.duration_minutes),
        tz: Some(request.tz.unwrap_or_else(|| old.rule.tz.name().to_string())),
        freq: request.freq.or(freq),
        interval: request.interval.or(Some(old.rule.interval)),
        byday: request.byday.or(byday),
        until_local,
        count,
    };
    let event = validate_event(&merged, default_tz).map_err(SplitError::Invalid)?;
    // Decides which later exceptions still name an occurrence once the change is applied.
    let new_rule = event.recurrence.as_ref().and_then(|spec| {
        Some(Rule {
            starts_at_local: event.starts_at_local,
            duration_minutes: event.duration_minutes,
            tz: event.tz,
            freq: Some(Freq::parse(spec.freq)?),
            interval: spec.interval,
            byday: spec.byday.map(recurrence::parse_byday).unwrap_or_default(),
            until_local: spec.until_local,
            count: spec.count,
        })
    });

    let new_id = insert_event(
        &mut *tx,
        event.title,
        event.starts_at_local,
        event.duration_minutes,
        event.tz,
        &old.source,
        source_ref,
        event.recurrence,
    )
    .await?;

    for occurrence in load_exceptions(&mut *tx, id).await?.into_keys() {
        if occurrence < at {
            continue;
        }
        let key = occurrence.format(LOCAL_FORMAT).to_string();
        if new_rule
            .as_ref()
            .is_some_and(|rule| is_occurrence(rule, occurrence))
        {
            sqlx::query(
                "UPDATE calendar_exceptions SET event_id = ?
                  WHERE event_id = ? AND occurrence_local = ?",
            )
            .bind(new_id)
            .bind(id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM calendar_exceptions WHERE event_id = ? AND occurrence_local = ?",
            )
            .bind(id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
        }
    }

    if before == 0 {
        // Nothing of the old series is left; an empty event would only be clutter.
        sqlx::query("DELETE FROM calendar_events WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    } else {
        // `until_local` is inclusive, hence the second; and a rule never carries both ends.
        let until = at - Duration::seconds(1);
        sqlx::query("UPDATE calendar_events SET until_local = ?, count_n = NULL WHERE id = ?")
            .bind(until.format(LOCAL_FORMAT).to_string())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(new_id)
}

#[derive(Serialize)]
struct CalendarConfigView {
    default_tz: String,
    working_hours_start: String,
    working_hours_end: String,
    working_weekdays: Vec<String>,
}

/// `GET /calendar/config` — what the shell needs to render times the way the daemon reads them.
pub async fn get_config(State(state): State<AppState>) -> impl IntoResponse {
    axum::Json(CalendarConfigView {
        default_tz: state.calendar.default_tz.name().to_string(),
        working_hours_start: state
            .calendar
            .working_hours
            .start
            .format("%H:%M")
            .to_string(),
        working_hours_end: state.calendar.working_hours.end.format("%H:%M").to_string(),
        working_weekdays: state
            .calendar
            .working_hours
            .weekdays
            .iter()
            .map(|weekday| weekday.to_string())
            .collect(),
    })
}

#[derive(Serialize)]
struct BusyView {
    busy: bool,
}

/// `GET /calendar/busy` — the same answer the notifier gets, so it can be checked by hand.
pub async fn get_busy(State(state): State<AppState>) -> impl IntoResponse {
    axum::Json(BusyView {
        busy: busy_at(&state.pool, Utc::now()).await,
    })
}

fn db_error(error: sqlx::Error) -> axum::response::Response {
    tracing::warn!(%error, "calendar: database access failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "database error").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const LISBON: Tz = chrono_tz::Europe::Lisbon;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn local(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, LOCAL_FORMAT).expect("a valid local timestamp")
    }

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("a valid instant")
            .with_timezone(&Utc)
    }

    async fn one_off(pool: &sqlx::SqlitePool, starts: &str, minutes: i64) -> i64 {
        insert_event(
            pool,
            "standup",
            local(starts),
            minutes,
            LISBON,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert")
    }

    #[tokio::test]
    async fn an_event_is_reported_in_a_window_that_overlaps_it() {
        let pool = test_pool().await;
        one_off(&pool, "2026-08-03T09:00:00", 60).await;

        let found = occurrences(
            &pool,
            utc("2026-08-03T00:00:00Z"),
            utc("2026-08-04T00:00:00Z"),
        )
        .await
        .expect("the read to succeed");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "standup");
        assert_eq!(found[0].occurrence_local, "2026-08-03T09:00:00");
        assert_eq!(found[0].source, "human");
    }

    #[tokio::test]
    async fn recurrence_of_names_only_the_repeating_events() {
        let pool = test_pool().await;
        let once = one_off(&pool, "2026-08-03T09:00:00", 60).await;
        let weekly = insert_event(
            &pool,
            "gym",
            local("2026-08-04T07:00:00"),
            60,
            LISBON,
            "human",
            None,
            Some(RecurrenceSpec {
                freq: "weekly",
                interval: 1,
                byday: None,
                until_local: None,
                count: None,
            }),
        )
        .await
        .expect("the event to insert");
        let found = recurrence_of(&pool, &[once, weekly])
            .await
            .expect("the read");
        assert_eq!(found.len(), 1);
        assert_eq!(found.get(&weekly).map(String::as_str), Some("weekly"));
    }

    #[tokio::test]
    async fn busy_is_true_inside_an_event_and_false_on_either_side() {
        let pool = test_pool().await;
        // 09:00 Lisbon in August is 08:00Z, so the event runs 08:00Z-09:00Z.
        one_off(&pool, "2026-08-03T09:00:00", 60).await;

        assert!(!busy_at(&pool, utc("2026-08-03T07:59:00Z")).await);
        assert!(!busy_at(&pool, utc("2026-08-03T07:59:59.500Z")).await);
        assert!(busy_at(&pool, utc("2026-08-03T08:59:59.500Z")).await);
        assert!(
            busy_at(&pool, utc("2026-08-03T08:00:00Z")).await,
            "the start instant counts as busy"
        );
        assert!(busy_at(&pool, utc("2026-08-03T08:30:00Z")).await);
        assert!(
            !busy_at(&pool, utc("2026-08-03T09:00:00Z")).await,
            "the end instant does not — an event is a half-open interval, or back-to-back meetings overlap"
        );
    }

    /// The work window only confines proposed slots; it never decides whether you are busy.
    #[tokio::test]
    async fn busy_ignores_the_work_window() {
        let pool = test_pool().await;
        // A Sunday at 22:00 Lisbon (21:00Z in August): outside 09:00-18:00 weekdays.
        one_off(&pool, "2026-08-02T22:00:00", 60).await;

        assert!(busy_at(&pool, utc("2026-08-02T21:30:00Z")).await);
    }

    /// An unreadable database must not turn into silence.
    #[tokio::test]
    async fn an_unreadable_calendar_reports_free_so_the_notification_still_goes_out() {
        let pool = test_pool().await;
        one_off(&pool, "2026-08-03T09:00:00", 60).await;
        pool.close().await;

        assert!(
            !busy_at(&pool, utc("2026-08-03T08:30:00Z")).await,
            "mid-event, but unreadable: the answer must be 'free' so the message still arrives"
        );
    }

    #[tokio::test]
    async fn a_cancelled_occurrence_stops_making_you_busy() {
        let pool = test_pool().await;
        let id = insert_event(
            &pool,
            "standup",
            local("2026-08-03T09:00:00"),
            60,
            LISBON,
            "human",
            None,
            Some(RecurrenceSpec {
                freq: "daily",
                interval: 1,
                byday: None,
                until_local: None,
                count: None,
            }),
        )
        .await
        .expect("the event to insert");

        assert!(busy_at(&pool, utc("2026-08-04T08:30:00Z")).await);

        upsert_exception(
            &pool,
            id,
            local("2026-08-04T09:00:00"),
            "cancelled",
            None,
            None,
        )
        .await;

        assert!(!busy_at(&pool, utc("2026-08-04T08:30:00Z")).await);
        assert!(
            busy_at(&pool, utc("2026-08-05T08:30:00Z")).await,
            "the rest of the series is untouched"
        );
    }

    #[test]
    fn the_configured_work_window_is_the_one_used() {
        let runtime = CalendarRuntime::from_config(&crate::config::CalendarConfig {
            working_hours_start: "10:00".to_string(),
            working_hours_end: "16:30".to_string(),
            working_weekdays: vec!["sat".to_string()],
            ..Default::default()
        });

        let hours = runtime.working_hours;
        assert_eq!(hours.start, NaiveTime::from_hms_opt(10, 0, 0).unwrap());
        assert_eq!(hours.end, NaiveTime::from_hms_opt(16, 30, 0).unwrap());
        assert_eq!(hours.weekdays, vec![Weekday::Sat]);
    }

    #[tokio::test]
    async fn a_later_occurrence_moved_earlier_makes_you_busy() {
        let pool = test_pool().await;
        let id = insert_event(
            &pool,
            "standup",
            local("2026-08-03T09:00:00"),
            60,
            LISBON,
            "human",
            None,
            Some(RecurrenceSpec {
                freq: "weekly",
                interval: 1,
                byday: None,
                until_local: None,
                count: None,
            }),
        )
        .await
        .expect("the event to insert");

        upsert_exception(
            &pool,
            id,
            local("2026-08-17T09:00:00"),
            "moved",
            Some(local("2026-08-04T15:00:00")),
            Some(60),
        )
        .await;

        assert!(busy_at(&pool, utc("2026-08-04T14:30:00Z")).await);
    }

    #[tokio::test]
    async fn moving_an_occurrence_twice_relocates_it_rather_than_duplicating_it() {
        let pool = test_pool().await;
        let id = one_off(&pool, "2026-08-03T09:00:00", 60).await;

        upsert_exception(
            &pool,
            id,
            local("2026-08-03T09:00:00"),
            "moved",
            Some(local("2026-08-03T15:00:00")),
            Some(30),
        )
        .await;
        upsert_exception(
            &pool,
            id,
            local("2026-08-03T09:00:00"),
            "moved",
            Some(local("2026-08-03T17:00:00")),
            Some(45),
        )
        .await;

        let found = occurrences(
            &pool,
            utc("2026-08-03T00:00:00Z"),
            utc("2026-08-04T00:00:00Z"),
        )
        .await
        .expect("the read to succeed");

        assert_eq!(found.len(), 1, "one occurrence, moved twice");
        assert_eq!(found[0].starts_at, utc("2026-08-03T16:00:00Z"));
    }

    /// A row nobody can parse must cost only itself.
    #[tokio::test]
    async fn an_event_with_an_unknown_time_zone_is_skipped_without_hiding_the_others() {
        let pool = test_pool().await;
        one_off(&pool, "2026-08-03T09:00:00", 60).await;
        sqlx::query(
            "INSERT INTO calendar_events
                 (starts_at_local, tz, duration_minutes, title, source, created_at)
             VALUES ('2026-08-03T10:00:00', 'Mars/Olympus_Mons', 60, 'broken', 'human', '2026-08-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .expect("the row to insert");

        let found = occurrences(
            &pool,
            utc("2026-08-03T00:00:00Z"),
            utc("2026-08-04T00:00:00Z"),
        )
        .await
        .expect("the read to succeed");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "standup");
    }

    #[tokio::test]
    async fn a_free_slot_lands_inside_working_hours_and_avoids_a_booked_one() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };
        // Monday 3 August 2026, 09:00-11:00 local is taken.
        one_off(&pool, "2026-08-03T09:00:00", 120).await;

        let slot = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T06:00:00Z"))
            .await
            .expect("the read to succeed")
            .expect("a slot within the fortnight");

        assert_eq!(
            slot,
            local("2026-08-03T11:00:00"),
            "the first aligned hour after the booked block, still inside 09:00-18:00"
        );
    }

    #[tokio::test]
    async fn a_slot_is_never_proposed_outside_working_hours() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };

        // 22:00 Lisbon on a Monday: the next working moment is Tuesday morning.
        let slot = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T21:00:00Z"))
            .await
            .expect("the read to succeed")
            .expect("a slot within the fortnight");

        assert_eq!(slot, local("2026-08-04T09:00:00"));
    }

    #[tokio::test]
    async fn a_slot_skips_the_weekend() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };

        // Friday 7 August 2026 at 18:30 local — after hours, and the weekend is not working time.
        let slot = next_free_slot(&pool, &runtime, 60, utc("2026-08-07T17:30:00Z"))
            .await
            .expect("the read to succeed")
            .expect("a slot within the fortnight");

        assert_eq!(slot, local("2026-08-10T09:00:00"), "the following Monday");
    }

    #[tokio::test]
    async fn a_slot_that_would_run_past_the_working_day_is_not_offered() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };

        // 17:30 local leaves half an hour; a 60-minute task must go to the next day.
        let slot = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T16:30:00Z"))
            .await
            .expect("the read to succeed")
            .expect("a slot within the fortnight");

        assert_eq!(slot, local("2026-08-04T09:00:00"));
    }

    #[test]
    fn the_default_work_window_is_nine_to_eighteen_on_weekdays() {
        let hours = WorkingHours::default();
        assert_eq!(hours.start, NaiveTime::from_hms_opt(9, 0, 0).unwrap());
        assert_eq!(hours.end, NaiveTime::from_hms_opt(18, 0, 0).unwrap());
        assert_eq!(
            hours.weekdays,
            vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri
            ]
        );
    }

    /// Both edges of the window are usable: a slot may start at the opening instant and may end
    /// exactly at the closing one.
    #[tokio::test]
    async fn a_slot_may_start_at_opening_and_end_exactly_at_closing() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };

        // 08:50 local (07:50Z): the first aligned quarter is 09:00, the opening instant.
        let opening = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T07:50:00Z"))
            .await
            .expect("the read to succeed");
        assert_eq!(opening, Some(local("2026-08-03T09:00:00")));

        // 16:50 local: a 60-minute slot at 17:00 ends exactly at 18:00 and is allowed.
        let closing = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T15:50:00Z"))
            .await
            .expect("the read to succeed");
        assert_eq!(closing, Some(local("2026-08-03T17:00:00")));
    }

    /// A slot must not overlap a booked event, but may end where one starts or begin where one
    /// ends (half-open).
    #[tokio::test]
    async fn a_slot_may_begin_exactly_where_an_event_ends() {
        let pool = test_pool().await;
        let runtime = CalendarRuntime {
            default_tz: LISBON,
            working_hours: WorkingHours::default(),
            propose_for_actions: false,
        };
        one_off(&pool, "2026-08-03T10:00:00", 60).await;

        // 08:50 local: 09:00-10:00 ends exactly where the event starts.
        let before = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T07:50:00Z"))
            .await
            .expect("the read to succeed");
        assert_eq!(before, Some(local("2026-08-03T09:00:00")));

        // 09:50 local: 10:00 is taken, and the next slot begins exactly where the event ends.
        let after = next_free_slot(&pool, &runtime, 60, utc("2026-08-03T08:50:00Z"))
            .await
            .expect("the read to succeed");
        assert_eq!(after, Some(local("2026-08-03T11:00:00")));
    }

    /// Migration 0046: columns, UNIQUE (event_id, occurrence_local) and ON DELETE CASCADE.
    #[tokio::test]
    async fn the_schema_enforces_unique_exceptions_and_cascades_on_delete() {
        let pool = test_pool().await;

        for (table, columns) in [
            (
                "calendar_events",
                vec![
                    "id",
                    "starts_at_local",
                    "tz",
                    "duration_minutes",
                    "title",
                    "source",
                    "source_ref",
                    "freq",
                    "interval_n",
                    "byday",
                    "until_local",
                    "count_n",
                    "created_at",
                ],
            ),
            (
                "calendar_exceptions",
                vec![
                    "id",
                    "event_id",
                    "occurrence_local",
                    "kind",
                    "moved_to_local",
                    "moved_duration_minutes",
                ],
            ),
            (
                "pending_notifications",
                vec!["id", "kind", "summary", "queued_at", "delivered_at"],
            ),
        ] {
            let mut found: Vec<String> =
                sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                    .bind(table)
                    .fetch_all(&pool)
                    .await
                    .expect("table info");
            found.sort();
            let mut expected: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
            expected.sort();
            assert_eq!(found, expected, "columns of {table}");
        }

        let id = one_off(&pool, "2026-08-03T09:00:00", 30).await;
        let insert = |occurrence: &'static str| {
            sqlx::query(
                "INSERT INTO calendar_exceptions (event_id, occurrence_local, kind)
                 VALUES (?, ?, 'cancelled')",
            )
            .bind(id)
            .bind(occurrence)
            .execute(&pool)
        };
        insert("2026-08-03T09:00:00")
            .await
            .expect("first exception");
        assert!(
            insert("2026-08-03T09:00:00").await.is_err(),
            "the same occurrence of the same event cannot have two exceptions"
        );
        insert("2026-08-10T09:00:00")
            .await
            .expect("another occurrence is fine");

        sqlx::query("DELETE FROM calendar_events WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .expect("delete");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_exceptions")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(left, 0, "deleting the event removes its exceptions");
    }

    #[tokio::test]
    async fn an_event_created_from_a_proposal_says_so() {
        let pool = test_pool().await;
        insert_event(
            &pool,
            "write the reply",
            local("2026-08-03T14:00:00"),
            45,
            LISBON,
            "proposal",
            Some(7),
            None,
        )
        .await
        .expect("the event to insert");

        let found = occurrences(
            &pool,
            utc("2026-08-03T00:00:00Z"),
            utc("2026-08-04T00:00:00Z"),
        )
        .await
        .expect("the read to succeed");

        assert_eq!(found[0].source, "proposal");
    }

    #[tokio::test]
    async fn the_busy_window_uses_the_zone_the_event_was_written_in() {
        let pool = test_pool().await;
        insert_event(
            &pool,
            "call",
            local("2026-08-03T09:00:00"),
            60,
            chrono_tz::America::New_York,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert");

        assert!(
            busy_at(&pool, utc("2026-08-03T13:30:00Z")).await,
            "09:00 in New York in August is 13:00Z"
        );
        assert!(!busy_at(&pool, utc("2026-08-03T08:30:00Z")).await);
    }

    /// Guards the claim the whole storage decision rests on: the wall clock is what recurs.
    #[tokio::test]
    async fn a_weekly_event_keeps_its_wall_clock_across_the_autumn_change() {
        let pool = test_pool().await;
        insert_event(
            &pool,
            "weekly",
            local("2026-10-19T09:00:00"),
            60,
            LISBON,
            "human",
            None,
            Some(RecurrenceSpec {
                freq: "weekly",
                interval: 1,
                byday: None,
                until_local: None,
                count: None,
            }),
        )
        .await
        .expect("the event to insert");

        assert!(
            busy_at(&pool, utc("2026-10-19T08:30:00Z")).await,
            "before the change, 09:00 local is 08:00Z"
        );
        assert!(
            busy_at(&pool, utc("2026-10-26T09:30:00Z")).await,
            "after it, the same 09:00 local is 09:00Z"
        );
        assert!(
            !busy_at(&pool, utc("2026-10-26T08:30:00Z")).await,
            "and the old instant is no longer the meeting"
        );
    }

    #[tokio::test]
    async fn the_utc_offset_helper_is_used_rather_than_assumed() {
        // Pins the assumption the tests above lean on, so a tzdata change fails here first.
        let at = LISBON
            .with_ymd_and_hms(2026, 8, 3, 9, 0, 0)
            .single()
            .expect("an unambiguous instant");
        assert_eq!(at.with_timezone(&Utc), utc("2026-08-03T08:00:00Z"));
    }

    // ── the `action` class's destination ─────────────────────────────────────────────────────

    async fn state_with(pool: sqlx::SqlitePool, propose: bool) -> AppState {
        AppState {
            startup_config: Default::default(),
            token: crate::auth::Token("test-token".into()),
            pool,
            channels: Default::default(),
            runner: std::sync::Arc::new(crate::execution::runner::FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: std::sync::Arc::new(crate::state::EmailRuntime::default()),
            voice: std::sync::Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: std::sync::Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: std::sync::Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: std::sync::Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: std::sync::Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: std::sync::Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: std::sync::Arc::new(CalendarRuntime {
                default_tz: LISBON,
                working_hours: WorkingHours::default(),
                propose_for_actions: propose,
            }),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            run_handles: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            run_messages: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    async fn pending_calendar_proposals(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM proposals WHERE kind = 'calendar-event' AND status = 'pending'",
        )
        .fetch_one(pool)
        .await
        .expect("proposals to be countable")
    }

    /// Proposing time for actions ships off by default.
    #[tokio::test]
    async fn no_time_is_proposed_while_the_feature_is_off() {
        let state = state_with(test_pool().await, false).await;

        let filed = propose_time_for_action(&state, 1, Some("review the contract"))
            .await
            .expect("the call to succeed");

        assert!(filed.is_none());
        assert_eq!(pending_calendar_proposals(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn an_action_message_gets_one_proposal_however_often_it_is_triaged() {
        let state = state_with(test_pool().await, true).await;

        let first = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed");
        let second = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed");

        assert!(first.is_some());
        assert!(
            second.is_none(),
            "a second pass over the same message must not file a second proposal"
        );
        assert_eq!(pending_calendar_proposals(&state.pool).await, 1);
    }

    /// The dedupe keys on the message, not on any calendar proposal being open.
    #[tokio::test]
    async fn a_different_message_still_gets_its_own_proposal() {
        let state = state_with(test_pool().await, true).await;

        propose_time_for_action(&state, 7, Some("one"))
            .await
            .expect("the call to succeed");
        propose_time_for_action(&state, 8, Some("another"))
            .await
            .expect("the call to succeed");

        assert_eq!(pending_calendar_proposals(&state.pool).await, 2);
    }

    #[tokio::test]
    async fn approving_a_proposal_writes_the_event_and_marks_the_decision() {
        let state = state_with(test_pool().await, true).await;
        let proposal_id = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed")
            .expect("a proposal");

        let event_id = approve_proposed_event(&state.pool, proposal_id)
            .await
            .expect("the approval to succeed");

        let (source, source_ref): (String, Option<i64>) =
            sqlx::query_as("SELECT source, source_ref FROM calendar_events WHERE id = ?")
                .bind(event_id)
                .fetch_one(&state.pool)
                .await
                .expect("the event to be readable");
        assert_eq!(source, "proposal");
        assert_eq!(
            source_ref,
            Some(proposal_id),
            "the event points back at the decision that created it"
        );

        let status: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&state.pool)
            .await
            .expect("the proposal to be readable");
        assert_eq!(status, "approved");
    }

    /// Without the compare-and-set a double click would book the same block twice.
    #[tokio::test]
    async fn approving_the_same_proposal_twice_books_only_one_event() {
        let state = state_with(test_pool().await, true).await;
        let proposal_id = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed")
            .expect("a proposal");

        approve_proposed_event(&state.pool, proposal_id)
            .await
            .expect("the first approval to succeed");
        let second = approve_proposed_event(&state.pool, proposal_id).await;

        assert!(matches!(second, Err(DecisionError::NotPending)));
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_events")
            .fetch_one(&state.pool)
            .await
            .expect("events to be countable");
        assert_eq!(events, 1);
    }

    #[tokio::test]
    async fn rejecting_a_proposal_leaves_no_trace_on_the_calendar() {
        let state = state_with(test_pool().await, true).await;
        let proposal_id = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed")
            .expect("a proposal");

        reject_proposed_event(&state.pool, proposal_id)
            .await
            .expect("the rejection to succeed");

        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_events")
            .fetch_one(&state.pool)
            .await
            .expect("events to be countable");
        assert_eq!(
            events, 0,
            "a declined suggestion is not a cancelled meeting"
        );
    }

    #[tokio::test]
    async fn a_proposed_block_lands_inside_working_hours() {
        let state = state_with(test_pool().await, true).await;
        let proposal_id = propose_time_for_action(&state, 7, Some("review the contract"))
            .await
            .expect("the call to succeed")
            .expect("a proposal");

        let event_id = approve_proposed_event(&state.pool, proposal_id)
            .await
            .expect("the approval to succeed");
        let starts_at_local: String =
            sqlx::query_scalar("SELECT starts_at_local FROM calendar_events WHERE id = ?")
                .bind(event_id)
                .fetch_one(&state.pool)
                .await
                .expect("the event to be readable");

        let starts = parse_local(&starts_at_local).expect("a stored local timestamp");
        let hours = WorkingHours::default();
        assert!(hours.weekdays.contains(&starts.weekday()));
        assert!(starts.time() >= hours.start && starts.time() < hours.end);
    }

    #[tokio::test]
    async fn a_long_subject_is_cut_rather_than_carried_whole() {
        let long = "x".repeat(200);
        let title = title_for_action(Some(&long));

        assert!(
            title.chars().count() <= MAX_TITLE_CHARS + 1,
            "plus the ellipsis"
        );
        assert!(title.ends_with('…'));
    }

    #[tokio::test]
    async fn a_message_with_no_subject_still_gets_a_readable_title() {
        assert_eq!(title_for_action(None), "follow up on a message");
        assert_eq!(title_for_action(Some("   ")), "follow up on a message");
    }

    async fn create_status(request: CreateEventRequest) -> StatusCode {
        let state = state_with(test_pool().await, false).await;
        create_event(State(state), axum::Json(request))
            .await
            .into_response()
            .status()
    }

    fn request(duration_minutes: i64, interval: Option<u32>) -> CreateEventRequest {
        CreateEventRequest {
            title: "standup".to_owned(),
            starts_at_local: "2026-08-03T09:00:00".to_owned(),
            duration_minutes,
            tz: Some("Europe/Lisbon".to_owned()),
            freq: interval.map(|_| "daily".to_owned()),
            interval,
            byday: None,
            until_local: None,
            count: None,
        }
    }

    #[tokio::test]
    async fn an_absurd_duration_is_refused_at_creation() {
        for minutes in [MAX_DURATION_MINUTES + 1, i64::MAX] {
            assert_eq!(
                create_status(request(minutes, None)).await,
                StatusCode::BAD_REQUEST
            );
        }
        assert_eq!(
            create_status(request(MAX_DURATION_MINUTES, None)).await,
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn an_absurd_interval_is_refused_at_creation() {
        assert_eq!(
            create_status(request(60, Some(u32::MAX))).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            create_status(request(60, Some(MAX_INTERVAL + 1))).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            create_status(request(60, Some(MAX_INTERVAL))).await,
            StatusCode::CREATED
        );
    }

    /// An out-of-bounds row (e.g. hand-edited) must not take the notifier loop down.
    #[tokio::test]
    async fn an_already_stored_extreme_row_does_not_panic_the_busy_check() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO calendar_events
                 (starts_at_local, tz, duration_minutes, title, source, freq, interval_n, created_at)
             VALUES ('2026-08-03T09:00:00', 'Europe/Lisbon', ?, 'huge', 'human', 'daily', 4294967295, '2026-08-01T00:00:00Z'),
                    ('2026-08-03T09:00:00', 'Europe/Lisbon', 60, 'wide', 'human', 'weekly', 4294967295, '2026-08-01T00:00:00Z')",
        )
        .bind(i64::MAX)
        .execute(&pool)
        .await
        .expect("rows to insert");

        let at = utc("2026-08-10T09:30:00Z");
        assert!(!busy_at(&pool, at).await);
        let found = occurrences(&pool, at, at + Duration::days(30))
            .await
            .expect("occurrences to be readable");
        assert!(found.iter().all(|occurrence| occurrence.title != "huge"));
    }

    async fn series(pool: &sqlx::SqlitePool, count: Option<u32>) -> i64 {
        insert_event(
            pool,
            "standup",
            local("2026-08-03T09:00:00"),
            60,
            LISBON,
            "proposal",
            Some(7),
            Some(RecurrenceSpec {
                freq: "daily",
                interval: 1,
                byday: None,
                until_local: None,
                count,
            }),
        )
        .await
        .expect("the series to insert")
    }

    /// Splits `id` at `at`, changing only the start when `starts` names one.
    async fn split_at(
        pool: &sqlx::SqlitePool,
        id: i64,
        at: &str,
        starts: Option<&str>,
    ) -> (StatusCode, Option<i64>) {
        let state = state_with(pool.clone(), false).await;
        let request = SplitRequest {
            occurrence_local: at.to_owned(),
            title: None,
            starts_at_local: starts.map(str::to_owned),
            duration_minutes: None,
            tz: None,
            freq: None,
            interval: None,
            byday: None,
            until_local: None,
            count: None,
        };
        let response = split_event(State(state), Path(id), axum::Json(request))
            .await
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a readable body");
        let new_id = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|body| body["id"].as_i64());
        (status, new_id)
    }

    /// `(event_id, occurrence_local)` of everything in the first fortnight of August.
    async fn august(pool: &sqlx::SqlitePool) -> Vec<(i64, String)> {
        occurrences(
            pool,
            utc("2026-08-01T00:00:00Z"),
            utc("2026-08-15T00:00:00Z"),
        )
        .await
        .expect("occurrences to be readable")
        .into_iter()
        .map(|found| (found.event_id, found.occurrence_local))
        .collect()
    }

    fn day(id: i64, day: u32, hour: u32) -> (i64, String) {
        (id, format!("2026-08-{day:02}T{hour:02}:00:00"))
    }

    #[tokio::test]
    async fn splitting_mid_series_hands_over_with_no_overlap_or_gap() {
        let pool = test_pool().await;
        let old = series(&pool, Some(5)).await;

        let (status, new) = split_at(
            &pool,
            old,
            "2026-08-05T09:00:00",
            Some("2026-08-05T10:00:00"),
        )
        .await;

        assert_eq!(status, StatusCode::CREATED);
        let new = new.expect("the new event's id");
        assert_eq!(
            august(&pool).await,
            vec![
                day(old, 3, 9),
                day(old, 4, 9),
                day(new, 5, 10),
                day(new, 6, 10),
                day(new, 7, 10),
            ]
        );
        let kept: (String, Option<i64>) =
            sqlx::query_as("SELECT source, source_ref FROM calendar_events WHERE id = ?")
                .bind(new)
                .fetch_one(&pool)
                .await
                .expect("the new event");
        assert_eq!(kept, ("proposal".to_owned(), Some(7)));
    }

    #[tokio::test]
    async fn a_split_series_inherits_only_the_remaining_count() {
        let pool = test_pool().await;
        let old = series(&pool, Some(5)).await;
        // A cancelled occurrence before the split still used up one of the five.
        upsert_exception(
            &pool,
            old,
            local("2026-08-04T09:00:00"),
            "cancelled",
            None,
            None,
        )
        .await;

        let (_, new) = split_at(&pool, old, "2026-08-05T09:00:00", None).await;

        let ends: Vec<(i64, Option<String>, Option<i64>)> =
            sqlx::query_as("SELECT id, until_local, count_n FROM calendar_events ORDER BY id")
                .fetch_all(&pool)
                .await
                .expect("both events");
        assert_eq!(
            ends,
            vec![
                (old, Some("2026-08-05T08:59:59".to_owned()), None),
                (new.expect("the new event's id"), None, Some(3)),
            ]
        );
    }

    #[tokio::test]
    async fn exceptions_follow_the_series_they_still_belong_to() {
        let pool = test_pool().await;
        let old = series(&pool, None).await;
        for at in [
            "2026-08-04T09:00:00",
            "2026-08-05T09:00:00",
            "2026-08-07T09:00:00",
        ] {
            upsert_exception(&pool, old, local(at), "cancelled", None, None).await;
        }

        let (_, new) = split_at(&pool, old, "2026-08-05T09:00:00", None).await;
        let new = new.expect("the new event's id");

        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT event_id, occurrence_local FROM calendar_exceptions
              ORDER BY occurrence_local",
        )
        .fetch_all(&pool)
        .await
        .expect("the exceptions");
        assert_eq!(
            rows,
            vec![
                (old, "2026-08-04T09:00:00".to_owned()),
                (new, "2026-08-05T09:00:00".to_owned()),
                (new, "2026-08-07T09:00:00".to_owned()),
            ]
        );

        // At a new hour the 7th is not an occurrence, so its cancellation is dropped.
        let (_, later) = split_at(
            &pool,
            new,
            "2026-08-06T09:00:00",
            Some("2026-08-06T11:00:00"),
        )
        .await;
        assert!(later.is_some());
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_exceptions")
            .fetch_one(&pool)
            .await
            .expect("a count");
        assert_eq!(left, 2, "the 4th and the 5th stay where they were");
    }

    #[tokio::test]
    async fn splitting_at_the_first_occurrence_leaves_no_empty_event() {
        let pool = test_pool().await;
        let old = series(&pool, Some(3)).await;

        let (status, new) = split_at(&pool, old, "2026-08-03T09:00:00", None).await;

        assert_eq!(status, StatusCode::CREATED);
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM calendar_events")
            .fetch_all(&pool)
            .await
            .expect("the events");
        assert_eq!(ids, vec![new.expect("the new event's id")]);
    }

    #[tokio::test]
    async fn a_split_at_something_that_is_not_an_occurrence_is_refused() {
        let pool = test_pool().await;
        let old = series(&pool, Some(3)).await;
        let single = one_off(&pool, "2026-08-10T09:00:00", 60).await;

        // Off the rule's hour, past its count, and an event that does not repeat.
        for (id, at) in [
            (old, "2026-08-04T10:00:00"),
            (old, "2026-08-06T09:00:00"),
            (single, "2026-08-10T09:00:00"),
        ] {
            let (status, _) = split_at(&pool, id, at, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{at}");
        }
        let (status, _) = split_at(&pool, single + 100, "2026-08-04T09:00:00", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(august(&pool).await.len(), 4, "nothing was changed");
    }
}
