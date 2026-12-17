//! "Handled today" listing and the unified reopen of answered decisions (D5, §S4.8).
//!
//! `GET /waiting/handled?since=` lists what the owner settled since an instant: decisions answered
//! in their own words (or by pressing a choice) and approvals approved or declined. Only a
//! decision can be reopened, and only one the owner answered: an approval frees or denies a real
//! action (a tool, a push) and there is no pending state to return to safely, so those items say
//! `reopenable: false` and `POST /waiting/items/{id}/reopen` answers 409 for them.
//!
//! Reopening clears the answer and puts the question back; it does not undo work the answer already
//! relaunched (`answer_and_relaunch`), it only asks again.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::build::{
    Projects, approval_item, decision_item_with, land_owner_request, recruit_item, stored_payloads,
    team_action_item,
};
use super::choose::Refusal;
use super::item::{Group, WaitingItem};
use crate::spec_backlog::store::StoreError;
use crate::state::AppState;

/// The most lines "Handled today" carries.
const HANDLED_MAX: usize = 50;
/// The verb of a decision whose answer matches none of its choices.
const ANSWERED: &str = "Answered";

/// One line of the handled list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HandledItem {
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: Value,
    pub title: String,
    pub past: String,
    pub answered_at: String,
    pub group: Option<Group>,
    pub reopenable: bool,
}

/// The envelope of `GET /waiting/handled`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HandledItems {
    pub v: u32,
    pub items: Vec<HandledItem>,
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, message.into())
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn line(item: &WaitingItem, past: String, at: DateTime<Utc>, reopenable: bool) -> HandledItem {
    HandledItem {
        id: item.id.clone(),
        item_type: serde_json::to_value(item.item_type).unwrap_or(Value::Null),
        title: item.title.clone(),
        past,
        answered_at: at.to_rfc3339_opts(SecondsFormat::Secs, true),
        group: item.group.clone(),
        reopenable,
    }
}

/// What the owner settled since `since`, newest first, at most [`HANDLED_MAX`].
pub async fn handled_since(pool: &SqlitePool, since: DateTime<Utc>) -> Vec<HandledItem> {
    let projects = Projects::load(pool).await;
    let mut out: Vec<HandledItem> = Vec::new();

    let answered =
        crate::spec_backlog::store::list_owner_decisions_by_status(pool, Some("answered"))
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "listing answered decisions failed");
                Vec::new()
            });
    let stored = stored_payloads(pool).await;
    for decision in &answered {
        let answer = decision
            .answer
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        let Some(at) = decision.answered_at.as_deref().and_then(instant) else {
            continue;
        };
        // A row the triage job answered is not the owner's doing.
        if answer.is_empty() || at < since || decision.triage.closed_reason.is_some() {
            continue;
        }
        let payload = stored.get(&decision.id).map(String::as_str);
        let item = decision_item_with(decision, &projects, payload, None);
        let past = item
            .choices
            .iter()
            .find(|choice| choice.answer.as_deref().map(str::trim) == Some(answer))
            .map_or_else(|| ANSWERED.to_owned(), |choice| choice.past.clone());
        let reopenable = item.reopenable && land_owner_request(&decision.id).is_none();
        out.push(line(&item, past, at, reopenable));
    }

    // Approvals decided since: no Reopen (§S4.8). The date prefix filter is a coarse, offset-proof
    // cut; the exact instant is checked below.
    let floor = (since - chrono::Duration::days(1)).to_rfc3339();
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM proposals WHERE status IN ('approved', 'rejected') \
         AND kind IN ('action-approval', 'team-action', 'agent-recruit') \
         AND decided_at IS NOT NULL AND decided_at >= ?1 ORDER BY decided_at DESC LIMIT 200",
    )
    .bind(&floor)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "listing decided proposals failed");
        Vec::new()
    });
    for id in ids {
        let Ok(Some(row)) = crate::proposals::get(pool, id).await else {
            continue;
        };
        let Some(at) = row.decided_at.as_deref().and_then(instant) else {
            continue;
        };
        if at < since {
            continue;
        }
        let item = match row.kind.as_str() {
            "team-action" => team_action_item(&row, &projects),
            "agent-recruit" => recruit_item(&row, &projects),
            _ => approval_item(&row, &projects),
        };
        let (wanted, fallback): (&[&str], &str) = if row.status == "approved" {
            (&["approve"], "Approved")
        } else {
            (&["reject", "decline-action", "decline"], "Declined")
        };
        let past = item
            .choices
            .iter()
            .find(|choice| wanted.contains(&choice.id.as_str()))
            .map_or_else(|| fallback.to_owned(), |choice| choice.past.clone());
        out.push(line(&item, past, at, false));
    }

    out.sort_by(|a, b| {
        b.answered_at
            .cmp(&a.answered_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(HANDLED_MAX);
    out
}

/// Puts the answered decision `id` (`dec:<raw>`) back to pending. Anything else is not reopenable.
pub async fn reopen(pool: &SqlitePool, id: &str) -> Result<(), Refusal> {
    let not_reopenable = || refuse(StatusCode::CONFLICT, "this item is not reopenable");
    let raw = id
        .strip_prefix("dec:")
        .filter(|raw| !raw.trim().is_empty())
        .ok_or_else(not_reopenable)?;
    // A landing the owner approved or refused went on to the git queue; it cannot be asked again.
    if land_owner_request(raw).is_some() {
        return Err(not_reopenable());
    }
    match crate::spec_backlog::triage_rules::reopen(pool, raw, "owner").await {
        Ok(()) => Ok(()),
        Err(StoreError::NotFound(_)) => Err(refuse(
            StatusCode::NOT_FOUND,
            format!("there is no waiting item {id}"),
        )),
        Err(StoreError::Invalid(_)) => {
            Err(refuse(StatusCode::CONFLICT, "this item is already open"))
        }
        Err(error) => {
            tracing::warn!(%error, "could not reopen the decision");
            Err(refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not reopen the decision",
            ))
        }
    }
}

fn error_body((status, message): Refusal) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message })))
}

/// The query of `GET /waiting/handled`.
#[derive(Debug, Deserialize)]
pub struct HandledQuery {
    pub since: Option<String>,
}

/// List what the owner has handled since an instant, newest first.
///
/// `since` is RFC 3339 and required (400 otherwise); at most 50 items.
pub async fn get_waiting_handled(
    State(state): State<AppState>,
    Query(query): Query<HandledQuery>,
) -> Result<Json<HandledItems>, (StatusCode, Json<Value>)> {
    let since = query.since.as_deref().and_then(instant).ok_or_else(|| {
        error_body(refuse(
            StatusCode::BAD_REQUEST,
            "since must be an RFC 3339 instant",
        ))
    })?;
    Ok(Json(HandledItems {
        v: 1,
        items: handled_since(&state.pool, since).await,
    }))
}

/// Put an answered waiting decision back to pending.
///
/// 204 on success; 404 unknown, 409 already open or not a reopenable kind of item.
pub async fn post_waiting_reopen(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    crate::door::uncancellable(async move { reopen(&state.pool, &id).await })
        .await
        .map_err(|status| error_body(refuse(status, "the reopen did not finish")))?
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(error_body)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decision(
        pool: &SqlitePool,
        id: &str,
        answer: Option<&str>,
        answered_at: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status, \
             proposed_answer, answer, answered_at) VALUES (?1, 'tree-a', 'node-a', 'Which?', \
             'agent', '2026-12-03T00:00:00Z', ?2, 'ten', ?3, ?4)",
        )
        .bind(id)
        .bind(if answer.is_some() { "answered" } else { "open" })
        .bind(answer)
        .bind(answered_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn at(text: &str) -> DateTime<Utc> {
        instant(text).unwrap()
    }

    async fn state_of(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, answer, answered_at FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn reopening_an_owner_answer_clears_it_and_asks_again() {
        let pool = crate::testdb::fresh_pool().await;
        decision(&pool, "d-1", Some("seven"), Some("2026-12-15T10:00:00Z")).await;

        reopen(&pool, "dec:d-1").await.unwrap();
        assert_eq!(
            state_of(&pool, "d-1").await,
            ("open".to_owned(), None, None)
        );

        // Open now: a second reopen is a 409, not a silent no-op.
        let again = reopen(&pool, "dec:d-1").await.unwrap_err();
        assert_eq!(again.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn an_unknown_decision_is_404_and_other_kinds_are_409() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(
            reopen(&pool, "dec:d-missing").await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        for id in [
            "prop:1",
            "vcs:2",
            "wheel:3",
            "merge:4",
            "excl:5",
            "team:6",
            "dec:land-owner-7-ab",
        ] {
            assert_eq!(
                reopen(&pool, id).await.unwrap_err().0,
                StatusCode::CONFLICT,
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn handled_lists_only_what_was_answered_since_newest_first_with_its_verb() {
        let pool = crate::testdb::fresh_pool().await;
        decision(&pool, "d-old", Some("seven"), Some("2026-12-14T23:00:00Z")).await;
        decision(&pool, "d-a", Some("seven"), Some("2026-12-15T09:00:00Z")).await;
        decision(&pool, "d-b", Some("ten"), Some("2026-12-15T11:00:00Z")).await;
        decision(&pool, "d-open", None, None).await;

        let items = handled_since(&pool, at("2026-12-15T00:00:00Z")).await;
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["dec:d-b", "dec:d-a"]);
        assert!(items.iter().all(|item| item.reopenable));
        // The accepted proposal's text names its choice; free words get the generic verb.
        assert_eq!(items[0].past, "Accepted");
        assert_eq!(items[1].past, "Answered");
        assert_eq!(items[0].answered_at, "2026-12-15T11:00:00Z");
    }

    #[tokio::test]
    async fn a_decided_approval_is_handled_without_reopen() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO proposals (kind, status, reasoning, tool_name, created_at, decided_at) \
             VALUES ('action-approval', 'approved', 'run it', 'Bash', '2026-12-15T07:00:00Z', \
             '2026-12-15T08:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let items = handled_since(&pool, at("2026-12-15T00:00:00Z")).await;
        assert_eq!(items.len(), 1);
        assert!(items[0].id.starts_with("prop:"));
        assert!(!items[0].reopenable);
        assert!(
            handled_since(&pool, at("2026-12-16T00:00:00Z"))
                .await
                .is_empty()
        );
    }
}
