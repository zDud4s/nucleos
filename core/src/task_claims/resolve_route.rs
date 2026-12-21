//! `POST /projects/{id}/tasks/{task}/resolve`: the owner closes a ticket whoever holds it. The
//! holder's own `done` route refuses everyone else, so a ticket whose holder is gone (or never
//! answers) had no way out over HTTP. The close goes through `Closer::Resolved`, so the stored
//! note reads `resolved: <note>` and the holder's next hook call hears a `TicketClosed` notice.
//! `auth` leaves the route to the owner's scopes and the handler refuses anything else again.

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Closer, store};
use crate::auth::{ApiTokenLevel, Scope};
use crate::state::AppState;

type Fail = (StatusCode, String);

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/projects/{id}/tasks/{task}/resolve",
        post(post_project_resolve),
    )
}

#[derive(Deserialize)]
struct ResolveBody {
    note: Option<String>,
}

/// Closes an `open` or `claimed` ticket of the project by resolution. A ticket already `done` answers
/// the same success again (a retry is harmless); one that is `abandoned` or still `probing` is a 409.
async fn post_project_resolve(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    axum::extract::Path((id, task)): axum::extract::Path<(String, i64)>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<Value>, Fail> {
    if !matches!(
        scope,
        Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin)
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "only the owner resolves a ticket".to_owned(),
        ));
    }
    resolve_ticket(
        &state.pool,
        &id,
        task,
        body.note.as_deref().unwrap_or(""),
        chrono::Utc::now(),
    )
    .await
    .map(Json)
}

async fn resolve_ticket(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    task: i64,
    note: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Value, Fail> {
    let note = note.trim();
    if note.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "note is required".to_owned()));
    }
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM task_claims WHERE id = ? AND project_id = ?")
            .bind(task)
            .bind(project_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let Some(status) = status else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("there is no ticket #{task} in this project"),
        ));
    };
    match status.as_str() {
        "done" => Ok(json!({ "id": task, "status": "done", "already_closed": true })),
        "open" | "claimed" => {
            if store::done(pool, task, Closer::Resolved, note, now)
                .await
                .map_err(internal)?
            {
                Ok(json!({ "id": task, "status": "done" }))
            } else {
                Err(not_resolvable(task, "it changed state meanwhile"))
            }
        }
        other => Err(not_resolvable(task, &format!("it is {other}"))),
    }
}

fn not_resolvable(task: i64, why: &str) -> Fail {
    (
        StatusCode::CONFLICT,
        format!("ticket #{task} cannot be resolved: {why}"),
    )
}

fn internal(error: sqlx::Error) -> Fail {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("task claims: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{ClaimOutcome, Holder, HolderKind, NewTask, Status, TaskKind, keys};
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    async fn post(
        state: &AppState,
        scope: Scope,
        uri: &str,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let app = routes().layer(Extension(scope)).with_state(state.clone());
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A ticket in `alpha` claimed by a run that is not the caller of the resolve route.
    async fn claimed_ticket(state: &AppState) -> i64 {
        let holder = Holder {
            kind: HolderKind::Run,
            id: "7".into(),
            worktree: "/w".into(),
        };
        let new = NewTask {
            key: keys::normalize("file:core/a.rs", std::path::Path::new("/repo")).unwrap(),
            kind: TaskKind::Declared,
            title: "fix core/a.rs".into(),
            detail: json!({}),
            guard_paths: vec![],
            hint_paths: vec![],
        };
        match store::claim(&state.pool, "alpha", new, &holder, chrono::Utc::now())
            .await
            .unwrap()
        {
            ClaimOutcome::Won { task, .. } => task.id,
            other => panic!("expected a won claim: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_owner_resolves_a_ticket_somebody_else_holds() {
        let state = crate::channels::testkit::state().await;
        let id = claimed_ticket(&state).await;
        let uri = format!("/projects/alpha/tasks/{id}/resolve");

        let (status, answer) = post(&state, Scope::Control, &uri, r#"{"note":"stale"}"#).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["status"], "done");
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, close_note FROM task_claims WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(row.0, Status::Done.as_str());
        assert_eq!(row.1.as_deref(), Some("resolved: stale"));

        // A retry on the closed ticket answers success and changes nothing.
        let (status, answer) = post(&state, Scope::Control, &uri, r#"{"note":"again"}"#).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["already_closed"], true);
        let note: Option<String> =
            sqlx::query_scalar("SELECT close_note FROM task_claims WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(note.as_deref(), Some("resolved: stale"));
    }

    #[tokio::test]
    async fn a_missing_or_blank_note_is_refused_and_the_ticket_stays_open() {
        let state = crate::channels::testkit::state().await;
        let id = claimed_ticket(&state).await;
        let uri = format!("/projects/alpha/tasks/{id}/resolve");

        for body in ["{}", r#"{"note":"   "}"#] {
            let (status, _) = post(&state, Scope::Control, &uri, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        let status: String = sqlx::query_scalar("SELECT status FROM task_claims WHERE id = ?")
            .bind(id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(status, "claimed");
    }

    #[tokio::test]
    async fn an_unknown_ticket_or_one_of_another_project_is_a_404() {
        let state = crate::channels::testkit::state().await;
        let id = claimed_ticket(&state).await;

        let (status, _) = post(
            &state,
            Scope::Control,
            "/projects/alpha/tasks/999999/resolve",
            r#"{"note":"x"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = post(
            &state,
            Scope::Control,
            &format!("/projects/beta/tasks/{id}/resolve"),
            r#"{"note":"x"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_run_scope_cannot_resolve_a_ticket() {
        let state = crate::channels::testkit::state().await;
        let id = claimed_ticket(&state).await;
        let (status, _) = post(
            &state,
            Scope::Run(7),
            &format!("/projects/alpha/tasks/{id}/resolve"),
            r#"{"note":"mine"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
