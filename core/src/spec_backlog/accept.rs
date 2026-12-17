//! Answering a decision, and accepting every proposed answer of one scope at once.
//!
//! `answer_one` is the single path an owner's answer takes, shared by `POST /decisions/{id}` and
//! `POST /decisions/accept-proposals`.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::spec_backlog::model::OwnerDecision;
use crate::spec_backlog::store;
use crate::state::AppState;
use crate::tree_job::decisions::DecisionError;

/// Why an answer was not recorded.
pub(crate) enum AnswerError {
    Blank,
    /// No such row, or an id of a kind that takes no answer.
    NotFound,
    AlreadyDecided,
    Invalid(String),
    Failed(String),
}

impl From<DecisionError> for AnswerError {
    fn from(error: DecisionError) -> Self {
        match error {
            DecisionError::NotFound(_) => Self::NotFound,
            DecisionError::AlreadyDecided(_) => Self::AlreadyDecided,
            DecisionError::Invalid(reason) => Self::Invalid(reason),
            error => Self::Failed(error.to_string()),
        }
    }
}

/// Whether an id names a row that takes an answer.
fn answerable(id: &str) -> bool {
    id.starts_with("sq-") || id.starts_with("d-")
}

/// Records the owner's answer to one decision and wakes the work it unblocks. Returns the question.
pub(crate) async fn answer_one(
    state: &AppState,
    id: &str,
    text: &str,
    widen: Option<&[String]>,
) -> Result<String, AnswerError> {
    if id.starts_with("sq-") {
        if text.trim().is_empty() {
            return Err(AnswerError::Blank);
        }
        return match crate::spec_backlog::answer(&state.pool, id, text, "shell").await {
            Ok(answered) => {
                if answered.reopened.is_some() {
                    crate::spec_backlog::relaunch_answered(state.clone());
                }
                Ok(answered.question)
            }
            Err(store::StoreError::NotFound(_)) => Err(AnswerError::NotFound),
            Err(store::StoreError::AlreadyDecided(_)) => Err(AnswerError::AlreadyDecided),
            Err(error) => Err(AnswerError::Failed(error.to_string())),
        };
    }
    if id.starts_with("d-") {
        let answered =
            crate::tree_job::open::answer_and_relaunch_widening(state, id, text, "shell", widen)
                .await?;
        return Ok(answered.decision.question);
    }
    Err(AnswerError::NotFound)
}

#[derive(Debug, Deserialize)]
struct AcceptRequest {
    /// A spec id or a tree id: every open decision of it.
    subject: Option<String>,
    ids: Option<Vec<String>>,
}

enum Scope {
    Subject(String),
    Ids(Vec<String>),
}

#[derive(Debug, Default, Serialize)]
struct Accepted {
    accepted: usize,
    skipped: usize,
    failed: Vec<Failure>,
}

#[derive(Debug, Serialize)]
struct Failure {
    id: String,
    reason: String,
}

/// `POST /decisions/accept-proposals`: the owner accepts every proposed answer in one scope.
pub(super) async fn post_accept_proposals(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let refuse = |status: StatusCode, error: String| (status, Json(json!({ "error": error })));
    let request: Option<AcceptRequest> = serde_json::from_slice(&body).ok();
    let scope = match request {
        Some(AcceptRequest {
            subject: Some(subject),
            ids: None,
        }) if !subject.trim().is_empty() => Scope::Subject(subject),
        Some(AcceptRequest {
            subject: None,
            ids: Some(ids),
        }) => Scope::Ids(ids),
        _ => {
            return Ok(refuse(
                StatusCode::BAD_REQUEST,
                "give exactly one of subject or ids".to_owned(),
            ));
        }
    };
    // Each answer writes durable state; a client that goes away must not leave the batch half-done.
    crate::door::uncancellable(async move {
        match accept(&state, scope).await {
            Ok(report) => (StatusCode::OK, Json(json!(report))),
            Err(error) => {
                tracing::warn!(%error, "could not list the decisions to accept");
                refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            }
        }
    })
    .await
}

async fn listed(
    state: &AppState,
    status: Option<&str>,
    subject: Option<String>,
) -> Result<Vec<OwnerDecision>, store::StoreError> {
    let filter = store::DecisionFilter {
        status: status.map(str::to_owned),
        spec: subject,
        ..Default::default()
    };
    store::list_owner_decisions_filtered(&state.pool, &filter).await
}

/// `POST /decisions/accept-proposals` for a list of ids, as the report JSON
/// (`{accepted, skipped, failed: [{id, reason}]}`). Shared with `POST /waiting/items/accept-proposals`.
pub(crate) async fn accept_ids(
    state: &AppState,
    ids: Vec<String>,
) -> Result<Value, store::StoreError> {
    accept(state, Scope::Ids(ids))
        .await
        .map(|report| json!(report))
}

async fn accept(state: &AppState, scope: Scope) -> Result<Accepted, store::StoreError> {
    let mut report = Accepted::default();
    let rows = match scope {
        Scope::Subject(subject) => listed(state, Some("open"), Some(subject)).await?,
        Scope::Ids(ids) => {
            // The default listing leaves out `closed` and `triage`, which are known ids too.
            let mut known = HashMap::new();
            for status in [None, Some("closed"), Some("triage")] {
                for row in listed(state, status, None).await? {
                    known.insert(row.id.clone(), row);
                }
            }
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                match known.remove(&id) {
                    Some(row) => rows.push(row),
                    None => report.failed.push(Failure {
                        id,
                        reason: "decision not found".to_owned(),
                    }),
                }
            }
            rows
        }
    };
    for row in rows {
        let proposal = row
            .triage
            .proposed_answer
            .as_deref()
            .filter(|text| !text.trim().is_empty());
        let Some(proposal) = proposal.filter(|_| row.status == "open" && answerable(&row.id))
        else {
            report.skipped += 1;
            continue;
        };
        let reason = match answer_one(state, &row.id, proposal, None).await {
            Ok(_) => {
                report.accepted += 1;
                continue;
            }
            // Somebody else answered or closed it since the listing.
            Err(AnswerError::AlreadyDecided) => {
                report.skipped += 1;
                continue;
            }
            Err(AnswerError::Blank) => "the answer is empty".to_owned(),
            Err(AnswerError::NotFound) => "decision not found".to_owned(),
            Err(AnswerError::Invalid(reason)) => format!("invalid answer: {reason}"),
            Err(AnswerError::Failed(error)) => {
                tracing::warn!(%error, id = %row.id, "could not accept the proposal");
                error
            }
        };
        report.failed.push(Failure { id: row.id, reason });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::spec_backlog::http::routes;

    async fn state() -> AppState {
        crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await
        .0
    }

    async fn post(state: &AppState, uri: &str, body: Value) -> (StatusCode, Value) {
        let app: Router = routes().with_state(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn question(state: &AppState, id: &str, status: &str, proposal: Option<&str>) {
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, status, proposed_answer, \
             created_at) VALUES (?, 'spec-a', 'Which?', ?, ?, '2026-12-03T00:00:00Z')",
        )
        .bind(id)
        .bind(status)
        .bind(proposal)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn decision(state: &AppState, id: &str, proposal: Option<&str>) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status, \
             proposed_answer) VALUES (?, 'tree-a', 'node-a', 'Which?', 'agent', \
             '2026-12-03T00:00:00Z', 'open', ?)",
        )
        .bind(id)
        .bind(proposal)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn row(state: &AppState, table: &str, id: &str) -> (String, Option<String>) {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT status, answer FROM {table} WHERE id = ?"
        )))
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    const URI: &str = "/decisions/accept-proposals";

    #[tokio::test]
    async fn the_body_names_exactly_one_scope() {
        let state = state().await;
        for body in [
            json!({}),
            json!({"subject": "spec-a", "ids": ["sq-1"]}),
            json!({"subject": " "}),
        ] {
            let (status, _) = post(&state, URI, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    async fn a_subject_accepts_only_its_open_proposals_and_a_rerun_accepts_nothing() {
        let state = state().await;
        question(&state, "sq-yes", "open", Some("ten")).await;
        question(&state, "sq-none", "open", None).await;
        question(&state, "sq-blank", "open", Some("  ")).await;
        question(&state, "sq-closed", "closed", Some("old")).await;
        decision(&state, "d-other", Some("other subject")).await;

        let (status, report) = post(&state, URI, json!({"subject": "spec-a"})).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(report, json!({"accepted": 1, "skipped": 2, "failed": []}));
        assert_eq!(
            row(&state, "spec_questions", "sq-yes").await,
            ("answered".to_owned(), Some("ten".to_owned()))
        );
        assert_eq!(row(&state, "spec_questions", "sq-none").await.0, "open");
        assert_eq!(row(&state, "decisions", "d-other").await.0, "open");

        let (_, again) = post(&state, URI, json!({"subject": "spec-a"})).await;
        assert_eq!(again, json!({"accepted": 0, "skipped": 2, "failed": []}));

        let (_, tree) = post(&state, URI, json!({"subject": "tree-a"})).await;
        assert_eq!(tree["accepted"], 1);
        assert_eq!(row(&state, "decisions", "d-other").await.0, "answered");
    }

    #[tokio::test]
    async fn ids_skip_notices_and_closed_rows_and_a_failure_does_not_abort_the_rest() {
        let state = state().await;
        question(&state, "sq-bad", "open", Some("boom")).await;
        question(&state, "sq-good", "open", Some("fine")).await;
        question(&state, "sq-closed", "closed", Some("old")).await;
        decision(&state, "pending-1", Some("notice")).await;
        decision(&state, "d-good", Some("yes")).await;
        sqlx::query(
            "CREATE TRIGGER refuse_one BEFORE UPDATE ON spec_questions WHEN OLD.id = 'sq-bad' \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, report) = post(
            &state,
            URI,
            json!({"ids": ["sq-bad", "sq-missing", "sq-closed", "pending-1", "sq-good", "d-good"]}),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["accepted"], 2, "{report}");
        assert_eq!(report["skipped"], 2, "{report}");
        let failed: Vec<&str> = report["failed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|failure| failure["id"].as_str().unwrap())
            .collect();
        assert_eq!(failed, ["sq-missing", "sq-bad"]);
        assert_eq!(row(&state, "spec_questions", "sq-good").await.0, "answered");
        assert_eq!(row(&state, "decisions", "d-good").await.0, "answered");
        assert_eq!(row(&state, "decisions", "pending-1").await.0, "open");
    }

    #[tokio::test]
    async fn an_accepted_proposal_and_a_typed_answer_both_reopen() {
        let state = state().await;
        question(&state, "sq-accepted", "open", Some("ten")).await;
        question(&state, "sq-typed", "open", Some("ten")).await;
        decision(&state, "d-accepted", Some("yes")).await;
        post(&state, URI, json!({"ids": ["sq-accepted", "d-accepted"]})).await;
        post(&state, "/decisions/sq-typed", json!({"answer": "eleven"})).await;

        for (table, id) in [
            ("spec_questions", "sq-accepted"),
            ("decisions", "d-accepted"),
        ] {
            let (status, _) = post(&state, &format!("/decisions/{id}/reopen"), json!({})).await;
            assert_eq!(status, StatusCode::OK, "{id}");
            assert_eq!(row(&state, table, id).await, ("open".to_owned(), None));
        }
        // An answer the owner typed reopens as well (waiting-rework decision D5).
        let (status, _) = post(&state, "/decisions/sq-typed/reopen", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            row(&state, "spec_questions", "sq-typed").await,
            ("open".to_owned(), None)
        );
    }
}
