//! Unified `choose` / `answer` / `accept-proposals` dispatch to the existing write handlers.
//!
//! The shell knows three routes, not eight: `POST /waiting/items/{id}/choose`, `.../answer` and
//! `POST /waiting/items/accept-proposals`. The id's namespace picks the handler that already does the
//! work (`answer_one`, `proposals::approve|reject`, `post_proposal_decline_action`,
//! `vcs::approve_for_owner|refuse_for_owner`), so a choice here cannot behave differently from the
//! same press on the old screen. The daemon never undoes a choice: the six-second undo window is the
//! shell's (the POST leaves only when it closes), so there is nothing to defer here.
//!
//! Errors are the existing ones: 404 unknown id, 409 already decided, 400 an empty or unknown reply.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::build::build_items;
use super::item::WaitingItem;
use crate::spec_backlog::AnswerError;
use crate::state::AppState;

/// A refusal: the status and the sentence that goes with it.
pub type Refusal = (StatusCode, String);

/// Where an item id leads.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// `dec:<id>`: a row of `decisions` or `spec_questions`.
    Decision(&'a str),
    /// `prop:`, `team:`, `recruit:`, `excl:`, `merge:` and `wheel:` all name a proposal.
    Proposal(i64),
    /// `vcs:<n>`: a queue request that waits for the owner.
    Vcs(i64),
}

fn target(id: &str) -> Option<Target<'_>> {
    if let Some(raw) = id.strip_prefix("dec:") {
        return (!raw.trim().is_empty()).then_some(Target::Decision(raw));
    }
    if let Some(n) = id.strip_prefix("vcs:") {
        return n.parse().ok().map(Target::Vcs);
    }
    ["prop:", "team:", "recruit:", "excl:", "merge:", "wheel:"]
        .iter()
        .find_map(|prefix| id.strip_prefix(prefix))
        .and_then(|n| n.parse().ok())
        .map(Target::Proposal)
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, message.into())
}

fn not_found(id: &str) -> Refusal {
    refuse(
        StatusCode::NOT_FOUND,
        format!("there is no waiting item {id}"),
    )
}

impl From<AnswerError> for Refusal {
    fn from(error: AnswerError) -> Self {
        match error {
            AnswerError::Blank => refuse(StatusCode::BAD_REQUEST, "the answer is empty"),
            AnswerError::NotFound => refuse(StatusCode::NOT_FOUND, "decision not found"),
            AnswerError::AlreadyDecided => {
                refuse(StatusCode::CONFLICT, "this item is already decided")
            }
            AnswerError::Invalid(reason) => {
                refuse(StatusCode::BAD_REQUEST, format!("invalid answer: {reason}"))
            }
            AnswerError::Failed(error) => {
                tracing::warn!(%error, "could not answer the decision");
                refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not answer the decision",
                )
            }
        }
    }
}

/// Records `text` as the answer of decision `raw`, through the path `POST /decisions/{id}` takes.
async fn answer_decision(state: &AppState, raw: &str, text: &str) -> Result<(), Refusal> {
    let answered = if raw.starts_with("sq-") || raw.starts_with("d-") {
        crate::spec_backlog::answer_one(state, raw, text, None)
            .await
            .map(|_| ())
    } else {
        // Ids `answer_one` does not name (a landing waiting on the owner, a ticket, a notice) are
        // still `decisions` rows, answered and relaunched the way a `d-` one is.
        crate::tree_job::open::answer_and_relaunch_widening(state, raw, text, "shell", None)
            .await
            .map(|_| ())
            .map_err(AnswerError::from)
    };
    answered.map_err(Refusal::from)
}

/// Whether a decision or spec question of this id exists at all, answered or not.
async fn decision_exists(pool: &SqlitePool, raw: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM decisions WHERE id = ?1 UNION ALL SELECT 1 FROM spec_questions WHERE id = ?1",
    )
    .bind(raw)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .is_some()
}

async fn find_item(pool: &SqlitePool, id: &str) -> Option<WaitingItem> {
    build_items(pool)
        .await
        .into_iter()
        .find(|item| item.id == id)
}

/// Presses choice `choice_id` of item `id`.
pub async fn choose(state: &AppState, id: &str, choice_id: &str) -> Result<(), Refusal> {
    match target(id).ok_or_else(|| not_found(id))? {
        Target::Decision(raw) => {
            let Some(item) = find_item(&state.pool, id).await else {
                // An answered decision leaves the inbox: say it was decided, not that it never was.
                return Err(if decision_exists(&state.pool, raw).await {
                    refuse(StatusCode::CONFLICT, "this item is already decided")
                } else {
                    not_found(id)
                });
            };
            let choice = item
                .choices
                .iter()
                .find(|choice| choice.id == choice_id)
                .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "this item has no such choice"))?;
            let text = choice
                .answer
                .as_deref()
                .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "this choice carries no answer"))?;
            if choice.id == super::templates::DROP_CHOICE && raw.starts_with("d-") {
                // "Drop branch": the existing drop path of `POST /decisions/{id}`, no relaunch.
                return crate::tree_job::decisions::answer_dropping(
                    &state.pool,
                    raw,
                    text,
                    "shell",
                )
                .await
                .map(|_| ())
                .map_err(|error| Refusal::from(AnswerError::from(error)));
            }
            answer_decision(state, raw, text).await
        }
        Target::Proposal(number) => choose_proposal(state, number, choice_id).await,
        Target::Vcs(number) => choose_vcs(state, number, choice_id).await,
    }
}

async fn choose_proposal(state: &AppState, id: i64, choice_id: &str) -> Result<(), Refusal> {
    match choice_id {
        "approve" | "approve-window" => {
            // Only a browser-wheel approval reads the seat; the others ignore it.
            let input = crate::proposals::ApproveInput {
                seat: (choice_id == "approve-window").then(|| "window".to_owned()),
                ..Default::default()
            };
            crate::proposals::approve(state, id, input)
                .await
                .map(|_| ())
                .map_err(|error| error.into_http(id))
        }
        "reject" => crate::proposals::reject(state, id).await.map_err(|error| {
            let status = error.into_status();
            refuse(status, format!("proposal {id}: {status}"))
        }),
        "decline-action" => crate::proposals::decline_action_and_label(state, id)
            .await
            .map(|_| ())
            .map_err(|(status, message)| refuse(status, message)),
        _ => Err(refuse(
            StatusCode::BAD_REQUEST,
            "this item has no such choice",
        )),
    }
}

/// "Drop branch" on an exhausted daemon merge: the tree owning the target branch is abandoned
/// through the existing abandon path, never a raw git delete; the merge then closes as the merge
/// of a dead tree.
async fn drop_merge_tree(state: &AppState, id: i64) -> Result<(), Refusal> {
    let row: Option<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT op, args, origin, status, project_id FROM vcs_requests WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(request_id = id, %error, "reading a git request to drop failed");
        refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not read the request",
        )
    })?;
    let Some((op, args, origin, status, project_id)) = row else {
        return Err(not_found(&format!("vcs:{id}")));
    };
    let target = match crate::execution::vcs::Op::from_stored(&op, &args) {
        Ok(crate::execution::vcs::Op::Merge { source, target })
            if origin == "daemon"
                && status == "escalated"
                && target.as_str().starts_with("tree/")
                && !source.as_str().starts_with("tree/") =>
        {
            target.as_str().to_owned()
        }
        _ => return Err(refuse(StatusCode::CONFLICT, "this item is already decided")),
    };
    let tree: Option<String> = sqlx::query_scalar(
        "SELECT id FROM tree_jobs WHERE project_id = ? AND feature_branch = ? AND state != ?",
    )
    .bind(&project_id)
    .bind(&target)
    .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
    .fetch_optional(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(request_id = id, %error, "finding the tree to drop failed");
        refuse(StatusCode::INTERNAL_SERVER_ERROR, "could not find the tree")
    })?;
    if let Some(tree) = tree {
        crate::tree_job::http::abandon_tree(state, &tree, "dropped from Waiting: merge conflict")
            .await
            .map_err(|(status, message)| refuse(status, message))?;
    }
    if let Err(error) = crate::execution::vcs::close_merges_of_dead_trees(&state.pool).await {
        tracing::warn!(request_id = id, %error, "closing the dropped tree's merge failed");
    }
    Ok(())
}

async fn choose_vcs(state: &AppState, id: i64, choice_id: &str) -> Result<(), Refusal> {
    use crate::execution::vcs::{self, DismissError};
    let decided = match choice_id {
        super::vcs_item::VCS_RETRY_CHOICE => vcs::retry_merge_now(&state.pool, id).await,
        super::vcs_item::VCS_DROP_CHOICE => return drop_merge_tree(state, id).await,
        "approve" => vcs::approve_for_owner(&state.pool, id).await,
        "reject" => vcs::refuse_for_owner(&state.pool, id).await,
        "dismiss" => vcs::dismiss(&state.pool, id).await,
        _ => {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "this item has no such choice",
            ));
        }
    };
    decided.map_err(|error| match error {
        DismissError::NotFound => not_found(&format!("vcs:{id}")),
        DismissError::NotOpen => refuse(StatusCode::CONFLICT, "this item is already decided"),
        DismissError::Db(error) => {
            tracing::warn!(request_id = id, %error, "deciding a paused git request failed");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not record the decision",
            )
        }
    })
}

/// Answers item `id` in the owner's own words; only a decision takes a reply.
pub async fn answer(state: &AppState, id: &str, text: &str) -> Result<(), Refusal> {
    let Target::Decision(raw) = target(id).ok_or_else(|| not_found(id))? else {
        return Err(refuse(StatusCode::CONFLICT, "this item takes no reply"));
    };
    if text.trim().is_empty() {
        return Err(AnswerError::Blank.into());
    }
    if let Some(item) = find_item(&state.pool, id).await
        && !item.answerable
    {
        return Err(refuse(StatusCode::CONFLICT, "this item takes no reply"));
    }
    answer_decision(state, raw, text).await
}

/// Accepts the proposal of every `dec:` item in `ids`; anything else counts as skipped. The report
/// is `POST /decisions/accept-proposals`' own, with failures named by item id.
pub async fn accept_proposals(state: &AppState, ids: Vec<String>) -> Result<Value, Refusal> {
    let total = ids.len();
    let raw: Vec<String> = ids
        .iter()
        .filter_map(|id| id.strip_prefix("dec:").map(str::to_owned))
        .collect();
    let others = total - raw.len();
    let mut report = crate::spec_backlog::accept_ids(state, raw)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not list the decisions to accept");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not list the decisions to accept",
            )
        })?;
    if let Some(skipped) = report.get("skipped").and_then(Value::as_u64) {
        report["skipped"] = json!(skipped + others as u64);
    }
    if let Some(failed) = report.get_mut("failed").and_then(Value::as_array_mut) {
        for row in failed {
            if let Some(id) = row.get("id").and_then(Value::as_str) {
                row["id"] = json!(format!("dec:{id}"));
            }
        }
    }
    Ok(report)
}

fn error_body((status, message): Refusal) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message })))
}

/// The body of `POST /waiting/items/{id}/choose`.
#[derive(Debug, Deserialize)]
pub struct ChooseRequest {
    pub choice_id: String,
}

/// The body of `POST /waiting/items/{id}/answer`.
#[derive(Debug, Deserialize)]
pub struct AnswerRequest {
    pub text: String,
}

/// The body of `POST /waiting/items/accept-proposals`.
#[derive(Debug, Deserialize)]
pub struct AcceptProposalsRequest {
    pub ids: Vec<String>,
}

/// Press one of a waiting item's choices.
///
/// 204 on success. Uncancellable: each choice writes durable state and may launch work.
pub async fn post_waiting_choose(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<ChooseRequest>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    crate::door::uncancellable(async move { choose(&state, &id, &request.choice_id).await })
        .await
        .map_err(|status| error_body(refuse(status, "the choice did not finish")))?
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(error_body)
}

/// Answer a waiting decision in the owner's own words.
///
/// 204 on success; 400 for an empty reply, 404 unknown, 409 decided or not answerable.
pub async fn post_waiting_answer(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<AnswerRequest>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    crate::door::uncancellable(async move { answer(&state, &id, &request.text).await })
        .await
        .map_err(|status| error_body(refuse(status, "the answer did not finish")))?
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(error_body)
}

/// Accept the proposed answer of several waiting decisions at once.
///
/// Same report as `POST /decisions/accept-proposals`; anything but a `dec:` id counts as skipped.
pub async fn post_waiting_accept_proposals(
    State(state): State<AppState>,
    Json(request): Json<AcceptProposalsRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    crate::door::uncancellable(async move { accept_proposals(&state, request.ids).await })
        .await
        .map_err(|status| error_body(refuse(status, "the batch did not finish")))?
        .map(Json)
        .map_err(error_body)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    async fn state() -> AppState {
        crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await
        .0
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

    async fn status_and_answer(state: &AppState, id: &str) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, answer FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    fn code(result: Result<(), Refusal>) -> Option<StatusCode> {
        result.err().map(|(status, _)| status)
    }

    async fn team_action(state: &AppState) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO proposals (kind, status, reasoning, created_at) \
             VALUES ('team-action', 'pending', 'send the summary', '2026-10-19T08:00:00+00:00') \
             RETURNING id",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[test]
    fn ids_lead_to_their_handler() {
        assert_eq!(target("dec:d-1"), Some(Target::Decision("d-1")));
        assert_eq!(
            target("dec:land-owner-3-ab"),
            Some(Target::Decision("land-owner-3-ab"))
        );
        assert_eq!(target("vcs:7"), Some(Target::Vcs(7)));
        for prefix in ["prop", "team", "recruit", "excl", "merge", "wheel"] {
            assert_eq!(target(&format!("{prefix}:12")), Some(Target::Proposal(12)));
        }
        for bad in ["", "dec:", "prop:x", "nope:1", "d-1", "vcs:"] {
            assert_eq!(target(bad), None, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn choosing_accept_answers_with_the_proposed_text_once() {
        let state = state().await;
        decision(&state, "d-1", Some("ten")).await;

        let first = choose(&state, "dec:d-1", "accept").await;
        assert_eq!(code(first), None);
        assert_eq!(
            status_and_answer(&state, "d-1").await,
            ("answered".to_owned(), Some("ten".to_owned()))
        );

        let second = choose(&state, "dec:d-1", "accept").await;
        assert_eq!(code(second), Some(StatusCode::CONFLICT));
    }

    #[tokio::test]
    async fn an_unknown_item_is_404_and_an_unknown_choice_is_400() {
        let state = state().await;
        decision(&state, "d-1", Some("ten")).await;

        assert_eq!(
            code(choose(&state, "dec:d-missing", "accept").await),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            code(choose(&state, "nonsense", "accept").await),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            code(choose(&state, "dec:d-1", "burn-it").await),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(status_and_answer(&state, "d-1").await.0, "open");
    }

    #[tokio::test]
    async fn answering_records_the_reply_once_and_refuses_an_empty_one() {
        let state = state().await;
        decision(&state, "d-1", None).await;

        assert_eq!(
            code(answer(&state, "dec:d-1", "   ").await),
            Some(StatusCode::BAD_REQUEST)
        );
        assert_eq!(status_and_answer(&state, "d-1").await.0, "open");

        assert_eq!(code(answer(&state, "dec:d-1", "do it").await), None);
        assert_eq!(
            status_and_answer(&state, "d-1").await,
            ("answered".to_owned(), Some("do it".to_owned()))
        );
        assert_eq!(
            code(answer(&state, "dec:d-1", "again").await),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            code(answer(&state, "dec:d-gone", "hello").await),
            Some(StatusCode::NOT_FOUND)
        );
    }

    #[tokio::test]
    async fn only_a_decision_takes_a_reply() {
        let state = state().await;
        let id = team_action(&state).await;
        assert_eq!(
            code(answer(&state, &format!("team:{id}"), "yes").await),
            Some(StatusCode::CONFLICT)
        );
    }

    #[tokio::test]
    async fn choosing_a_proposal_item_runs_the_proposal_handler_once() {
        let state = state().await;
        let id = team_action(&state).await;
        let item = format!("team:{id}");

        assert_eq!(code(choose(&state, &item, "approve").await), None);
        let status: String = sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_ne!(status, "pending");
        assert_eq!(
            code(choose(&state, &item, "approve").await),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            code(choose(&state, "team:424242", "approve").await),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            code(choose(&state, &item, "sing").await),
            Some(StatusCode::BAD_REQUEST)
        );
    }

    #[tokio::test]
    async fn an_unknown_git_request_is_404() {
        let state = state().await;
        assert_eq!(
            code(choose(&state, "vcs:424242", "approve").await),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            code(choose(&state, "vcs:1", "decline-action").await),
            Some(StatusCode::BAD_REQUEST)
        );
        // `dismiss` reaches `vcs::dismiss`, which names the missing request.
        assert_eq!(
            code(choose(&state, "vcs:424242", "dismiss").await),
            Some(StatusCode::NOT_FOUND)
        );
    }

    #[tokio::test]
    async fn accept_proposals_counts_like_the_decisions_route() {
        let state = state().await;
        decision(&state, "d-yes", Some("ten")).await;
        decision(&state, "d-none", None).await;
        let id = team_action(&state).await;

        let ids = vec![
            "dec:d-yes".to_owned(),
            "dec:d-none".to_owned(),
            "dec:d-ghost".to_owned(),
            format!("team:{id}"),
        ];
        let report = accept_proposals(&state, ids.clone()).await.unwrap();

        assert_eq!(report["accepted"], 1);
        // The row without a proposal and the item that is not a decision are skipped.
        assert_eq!(report["skipped"], 2);
        assert_eq!(report["failed"][0]["id"], "dec:d-ghost");
        assert_eq!(
            status_and_answer(&state, "d-yes").await,
            ("answered".to_owned(), Some("ten".to_owned()))
        );
        assert_eq!(status_and_answer(&state, "d-none").await.0, "open");

        let again = accept_proposals(&state, ids).await.unwrap();
        assert_eq!(again["accepted"], 0);
    }
}
