//! Moving a chat between machines, origin side: `preview`, `begin`, `finish` and `abort` under
//! `/assistant/chats/{chat_id}/transfer/`. They sit under `assistant`, the chat API, so an Admin
//! device reaches them like every other chat route (a `/chats/` prefix is refused to every device).
//! The state and its rules are `chats::transfer`; this file maps them onto the wire.

use super::*;
use crate::chats::transfer::{self, Refusal, When};
use crate::chats::transfer_package as package;
use serde_json::{Value, json};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/assistant/chats/{chat_id}/transfer/preview",
            get(get_transfer_preview),
        )
        .route(
            "/assistant/chats/{chat_id}/transfer/begin",
            post(post_transfer_begin),
        )
        .route(
            "/assistant/chats/{chat_id}/transfer/finish",
            post(post_transfer_finish),
        )
        .route(
            "/assistant/chats/{chat_id}/transfer/abort",
            post(post_transfer_abort),
        )
        .route(
            "/assistant/chats/{chat_id}/transfer/package",
            get(get_transfer_package),
        )
        .route(
            "/assistant/chats/import",
            post(post_chat_import).layer(DefaultBodyLimit::max(IMPORT_BODY_LIMIT)),
        )
}

/// A package holds a bundle, a diff, new files and a transcript, all base64: well past the default.
const IMPORT_BODY_LIMIT: usize = 768 * 1024 * 1024;

fn package_failure(failure: package::Failure) -> Failure {
    match failure {
        package::Failure::Refused(refusal) => refused(refusal),
        package::Failure::Problem(problem) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": problem })),
        ),
    }
}

#[derive(Deserialize)]
struct TransferQuery {
    transfer_id: String,
}

fn required_transfer_id(id: &str) -> Result<(), Failure> {
    if id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "transfer_id is required" })),
        ));
    }
    Ok(())
}

/// The frozen chat as a package: the code, the session, the queue. Needs the standing freeze of
/// `transfer_id` and confirms it alive.
async fn get_transfer_package(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Query(query): Query<TransferQuery>,
) -> Result<Json<package::Package>, Failure> {
    required_transfer_id(&query.transfer_id)?;
    let store = crate::sessions::default_root().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "this machine has no session store" })),
        )
    })?;
    let live = crate::assistant::chat_move::parked_now(&chat_id);
    package::build(&state.pool, &chat_id, &query.transfer_id, &store, live)
        .await
        .map(Json)
        .map_err(package_failure)
}

/// Unpacks a package on this machine and starts the interrupted turn. Repeating the same
/// `transfer_id` answers `already` and changes nothing.
async fn post_chat_import(
    State(state): State<AppState>,
    Query(query): Query<TransferQuery>,
    Json(body): Json<package::Package>,
) -> Result<Json<Value>, Failure> {
    required_transfer_id(&query.transfer_id)?;
    if body.transfer_id != query.transfer_id {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "the package belongs to another transfer" })),
        ));
    }
    let store = crate::sessions::default_root().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "this machine has no session store" })),
        )
    })?;
    match package::import(&state.pool, &body, &store)
        .await
        .map_err(package_failure)?
    {
        package::Imported::Already => Ok(Json(json!({ "already": true }))),
        package::Imported::Done { cwd, queued } => {
            if body.session.is_none() {
                // Sessionless arrival: the import already dropped the stored session, this also
                // clears a stale in-memory untrusted-read notice so it does not follow the chat.
                if let Err(error) =
                    crate::assistant::forget_session(&state.pool, &body.chat_id).await
                {
                    tracing::warn!(%error, chat_id = %body.chat_id, "could not reset the imported chat's session");
                }
            }
            if queued > 0 {
                crate::assistant::resume_queue_after_freeze(&state, &body.chat_id);
            }
            Ok(Json(json!({
                "already": false,
                "chat_id": body.chat_id,
                "cwd": cwd.map(|c| c.to_string_lossy().into_owned()),
                "queued": queued,
            })))
        }
    }
}

type Failure = (StatusCode, Json<Value>);

fn refused(refusal: Refusal) -> Failure {
    let status = match refusal {
        Refusal::NoSuchChat => StatusCode::NOT_FOUND,
        Refusal::AlreadyFrozen
        | Refusal::Moved(_)
        | Refusal::NotFrozenForThis
        | Refusal::OriginChangedAfterExpiry
        | Refusal::AlreadyHere => StatusCode::CONFLICT,
        Refusal::Store(ref error) => {
            tracing::warn!(%error, "a chat transfer step failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    let body = match refusal {
        Refusal::OriginChangedAfterExpiry => {
            json!({ "refusal": "origin_changed_after_expiry", "detail": refusal.message() })
        }
        _ => json!({ "error": refusal.message() }),
    };
    (status, Json(body))
}

fn store(error: sqlx::Error) -> Failure {
    refused(Refusal::Store(error))
}

/// The machine holding the chat's project, as the registry copy names it.
#[derive(Debug, PartialEq, serde::Serialize)]
struct ProjectHolder {
    project_uid: String,
    machine_id: String,
    name: String,
}

/// `transfer::Preview` plus who holds the chat's project, so the dialog can offer to follow it.
#[derive(serde::Serialize)]
struct PreviewBody {
    #[serde(flatten)]
    preview: transfer::Preview,
    project_holder: Option<ProjectHolder>,
}

/// The holder of the project the chat's folder belongs to. `None` for a chat with no folder, a
/// folder on no roster project, a project the registry does not know, or one nobody holds yet.
async fn project_holder_of(
    pool: &sqlx::SqlitePool,
    chat_id: &str,
) -> sqlx::Result<Option<ProjectHolder>> {
    use crate::central::{holder, registry, role};
    let Some(cwd) = crate::chats::cwd_of(pool, chat_id)
        .await?
        .filter(|cwd| !cwd.trim().is_empty())
    else {
        return Ok(None);
    };
    let by_root = crate::spec_backlog::finish::project_id_for_root(pool, &cwd)
        .await
        .ok()
        .flatten();
    let slug = match by_root {
        Some(slug) => slug,
        None => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            match crate::execution::vcs::project_for_worktree(
                pool,
                std::path::Path::new(&cwd),
                deadline,
            )
            .await
            {
                Ok(slug) => slug,
                Err(_) => return Ok(None),
            }
        }
    };
    let Some(held) = holder::of(pool, &slug).await? else {
        return Ok(None);
    };
    let own = crate::machine_id::get_or_create(pool).await?;
    let view = if role::get(pool).await? == role::Role::Central {
        registry::snapshot(pool).await?
    } else {
        registry::read_copy(pool).await?
    };
    Ok(view
        .projects
        .into_iter()
        .find(|project| {
            project.slug == slug
                && project.holder.as_ref() == Some(&held)
                && project.machines.iter().any(|m| m.machine_id == own)
        })
        .map(|project| {
            let name = project
                .machines
                .iter()
                .find(|machine| machine.machine_id == held.machine_id)
                .map_or_else(|| held.machine_id.clone(), |machine| machine.name.clone());
            ProjectHolder {
                project_uid: project.project_uid,
                machine_id: held.machine_id,
                name,
            }
        }))
}

/// What the dialog shows before the person confirms: what a move now would end, what stays behind,
/// whether the destination can take the code, and who holds the chat's project.
async fn get_transfer_preview(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<Json<PreviewBody>, Failure> {
    let running = crate::assistant::is_busy(&chat_id);
    let parked = crate::assistant::chat_move::parked_now(&chat_id);
    let preview = transfer::preview(&state.pool, &chat_id, running, &parked)
        .await
        .map_err(refused)?;
    let project_holder = project_holder_of(&state.pool, &chat_id)
        .await
        .map_err(store)?;
    Ok(Json(PreviewBody {
        preview,
        project_holder,
    }))
}

#[derive(Deserialize)]
struct BeginBody {
    when: When,
    transfer_id: String,
}

/// Freezes the chat; with `after_turn` the answer comes when the turn in flight has ended.
async fn post_transfer_begin(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<BeginBody>,
) -> Result<Json<crate::assistant::chat_move::Begun>, Failure> {
    if body.transfer_id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "transfer_id is required" })),
        ));
    }
    crate::assistant::chat_move::begin(&state, &chat_id, body.when, &body.transfer_id)
        .await
        .map(Json)
        .map_err(refused)
}

#[derive(Deserialize)]
struct FinishBody {
    transfer_id: String,
    to: String,
    to_name: Option<String>,
    /// The destination's stable machine id, when it reports one. `to` stays the caller's alias
    /// (or `name:...` for this machine) and is the fallback for peers that predate the id.
    #[serde(default)]
    to_machine_id: Option<String>,
}

/// The `moved_to` value: the destination's stable machine id when known, else the alias in `to`.
fn destination_value(body: &FinishBody) -> String {
    let name = body.to_name.as_deref().unwrap_or(&body.to);
    let id = body
        .to_machine_id
        .as_deref()
        .map(str::trim)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .unwrap_or(&body.to);
    json!({ "id": id, "name": name }).to_string()
}

/// The destination has the chat: this copy becomes read-only and points there.
async fn post_transfer_finish(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<FinishBody>,
) -> Result<StatusCode, Failure> {
    if body.to.trim().is_empty() || body.transfer_id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "transfer_id and to are required" })),
        ));
    }
    let destination = destination_value(&body);
    transfer::finish_at(
        &state.pool,
        &chat_id,
        &body.transfer_id,
        &destination,
        transfer::unix_now(),
    )
    .await
    .map_err(refused)?;
    // The session lives on the other machine now; a process kept here would only idle on it.
    crate::assistant::evict_live(&chat_id);
    package::forget(&chat_id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct AbortBody {
    transfer_id: String,
}

/// Any failure before `finish`: the chat goes on working here. Safe to repeat.
async fn post_transfer_abort(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<AbortBody>,
) -> Result<StatusCode, Failure> {
    required_transfer_id(&body.transfer_id)?;
    crate::assistant::chat_move::abort_and_resume(&state, &chat_id, &body.transfer_id)
        .await
        .map_err(store)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_changed_after_expiry_is_named_for_the_dialog() {
        let (status, Json(body)) = refused(Refusal::OriginChangedAfterExpiry);

        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body["refusal"].as_str(),
            Some("origin_changed_after_expiry")
        );
    }

    #[tokio::test]
    async fn post_transfer_abort_after_expiry_clears_the_remembered_move() {
        let state = super::super::tests::test_state().await;
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES ('c1', 'cloud', 'now')")
            .execute(&state.pool)
            .await
            .unwrap();
        crate::chats::transfer::freeze_at(&state.pool, "c1", "t-1", 1)
            .await
            .unwrap();
        package::remember("c1", true, vec![]);

        let status = post_transfer_abort(
            State(state.clone()),
            Path("c1".to_string()),
            Json(AbortBody {
                transfer_id: "t-1".to_string(),
            }),
        )
        .await;

        assert!(matches!(status, Ok(StatusCode::NO_CONTENT)));
        assert!(!package::is_remembered("c1"));
    }

    fn finish_body(to_machine_id: Option<&str>) -> FinishBody {
        FinishBody {
            transfer_id: "t-1".to_string(),
            to: "alias-1".to_string(),
            to_name: Some("Tower".to_string()),
            to_machine_id: to_machine_id.map(str::to_owned),
        }
    }

    #[test]
    fn the_move_destination_is_the_stable_machine_id_with_the_alias_as_fallback() {
        let with_id = destination_value(&finish_body(Some("2f1c0000-0000-4000-8000-000000000001")));
        assert_eq!(
            crate::chats::transfer::destination_id(&with_id),
            "2f1c0000-0000-4000-8000-000000000001"
        );
        assert_eq!(crate::chats::transfer::destination_name(&with_id), "Tower");

        // An older peer reports no id, or a blank one: the alias is what gets recorded.
        for missing in [None, Some(""), Some("  ")] {
            let value = destination_value(&finish_body(missing));
            assert_eq!(crate::chats::transfer::destination_id(&value), "alias-1");
        }
    }

    #[test]
    fn an_overlong_or_odd_machine_id_is_ignored_in_favour_of_the_alias() {
        let too_long = "a".repeat(65);
        for bad in [
            too_long.as_str(),
            "has space",
            "uu/id",
            "id\n1",
            "caf\u{e9}",
        ] {
            let value = destination_value(&finish_body(Some(bad)));
            assert_eq!(
                crate::chats::transfer::destination_id(&value),
                "alias-1",
                "{bad:?}"
            );
        }
        let at_limit = "a".repeat(64);
        let value = destination_value(&finish_body(Some(&at_limit)));
        assert_eq!(crate::chats::transfer::destination_id(&value), at_limit);
    }

    #[tokio::test]
    async fn finish_records_the_machine_id_as_the_destination() {
        let state = super::super::tests::test_state().await;
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES ('c2', 'cloud', 'now')")
            .execute(&state.pool)
            .await
            .unwrap();
        crate::chats::transfer::freeze_at(&state.pool, "c2", "t-1", 1)
            .await
            .unwrap();

        let result = post_transfer_finish(
            State(state.clone()),
            Path("c2".to_string()),
            Json(finish_body(Some("machine-uuid"))),
        )
        .await;

        assert!(matches!(result, Ok(StatusCode::NO_CONTENT)));
        let moved_to: String =
            sqlx::query_scalar("SELECT moved_to FROM chats WHERE chat_id = 'c2'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            crate::chats::transfer::destination_id(&moved_to),
            "machine-uuid"
        );
    }

    #[tokio::test]
    async fn post_transfer_abort_rejects_an_empty_transfer_id() {
        let state = super::super::tests::test_state().await;

        let result = post_transfer_abort(
            State(state),
            Path("c1".to_string()),
            Json(AbortBody {
                transfer_id: " ".to_string(),
            }),
        )
        .await;

        assert!(matches!(result, Err((StatusCode::BAD_REQUEST, _))));
    }

    async fn seed_project_chat(state: &AppState, root: &str, with_registry: bool) {
        sqlx::query(
            "INSERT INTO chats (chat_id, brain, created_at, cwd) VALUES ('c1', 'cloud', 'now', ?)",
        )
        .bind(root)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('proj', 'off', ?)",
        )
        .bind(root)
        .execute(&state.pool)
        .await
        .unwrap();
        if with_registry {
            sqlx::query(
                "INSERT INTO registry_copy (project_uid, slug, remote, machines) VALUES ('uid-1', 'proj', NULL, ?)",
            )
            .bind(format!(
                r#"[{{"machine_id":"m-tower","name":"Tower"}},{{"machine_id":"{}","name":"This"}}]"#,
                crate::machine_id::get_or_create(&state.pool).await.unwrap()
            ))
            .execute(&state.pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO holder_copy (project_uid, machine_id, epoch, synced_at) VALUES ('uid-1', 'm-tower', 3, 'now')",
            )
            .execute(&state.pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn preview_names_the_project_holder_for_a_chat_with_a_project() {
        let state = super::super::tests::test_state().await;
        let dir = tempfile::tempdir().unwrap();
        seed_project_chat(&state, dir.path().to_str().unwrap(), true).await;

        let Ok(Json(body)) = get_transfer_preview(State(state), Path("c1".to_string())).await
        else {
            panic!("the preview must answer");
        };

        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["project_holder"]["project_uid"], "uid-1");
        assert_eq!(value["project_holder"]["machine_id"], "m-tower");
        assert_eq!(value["project_holder"]["name"], "Tower");
        assert!(value["target_ok"].is_boolean(), "the old fields stay flat");
    }

    #[tokio::test]
    async fn preview_has_no_holder_for_a_chat_without_a_project() {
        let state = super::super::tests::test_state().await;
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES ('c1', 'cloud', 'now')")
            .execute(&state.pool)
            .await
            .unwrap();

        let Ok(Json(body)) = get_transfer_preview(State(state), Path("c1".to_string())).await
        else {
            panic!("the preview must answer");
        };

        let value = serde_json::to_value(&body).unwrap();
        assert!(value["project_holder"].is_null());
    }
}
