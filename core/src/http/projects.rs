//! The roster: adding, reading and removing projects (`/projects*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/projects", get(get_projects))
        // A literal segment ahead of the `/projects/{id}/…` routes; a project called `detect` would
        // be shadowed, so the folder travels as a query and needs no project id.
        .route("/projects/detect", get(get_project_detect))
        // `DELETE /projects/{id}` takes the row off the roster and touches nothing on a disk.
        .route("/projects/{id}", delete(delete_project))
        // Deleting the folder is the only irreversible act, so it is its own route and no flag on the
        // one above can reach it. The GET is what a person reads first: what exists nowhere else, and
        // whether the daemon would refuse anyway.
        .route(
            "/projects/{id}/folder",
            get(get_project_folder).delete(delete_project_folder),
        )
        // The GET is what a person reads before confirming, the POST the confirmation. In no table in
        // `auth.rs`, so Admin's by default-deny: it writes the gate command and an executable hook.
        .route(
            "/projects/{id}/onboard",
            get(get_project_onboarding).post(post_project_onboard),
        )
        // Outside the scope tables: changing where a project runs is owner-only.
        .route("/projects/{id}/repair", post(post_project_repair))
        .route(
            "/projects/{id}/repair/begin",
            post(post_project_repair_begin),
        )
        .route("/projects/{id}/readings", get(get_project_readings))
        .route("/projects/{id}/tests-map", get(get_project_tests_map))
        // Control/admin only: absent from the `auth.rs` scope tables; the handler re-checks the owner.
        .route(
            "/projects/{id}/ide-verify",
            post(crate::verify::provision::post_project_ide_verify),
        )
        // Two doors, not a PUT with a nullable field: naming nobody is a decision and withdrawing the
        // row is another, which null-versus-missing would blur.
        .route(
            "/projects/{id}/judge",
            post(post_project_judge).delete(delete_project_judge),
        )
        // The write boundary, served so a client need not guess it.
        .route("/projects/{id}/ownership", get(get_project_ownership))
}

/// How far back a reading looks. Absent is the default window, not zero days.
#[derive(Deserialize)]
pub(super) struct WindowQuery {
    pub(super) days: Option<i64>,
}

/// One roster row, plus the one thing about it that is not in the database.
///
/// `#[serde(flatten)]` keeps the wire shape the summary with a field added.
#[derive(serde::Serialize)]
pub(super) struct RosterEntry {
    /// Whether the recorded folder is on the disk: `None` = no folder was ever named (to finish),
    /// `Some(false)` = named but gone (broke), `Some(true)` = fine.
    pub(super) root_exists: Option<bool>,
    #[serde(flatten)]
    pub(super) summary: ProjectSummary,
}

pub(super) async fn get_projects(
    State(state): State<AppState>,
) -> Result<Json<Vec<RosterEntry>>, StatusCode> {
    let summaries = autopilot::project_roster(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    /*
       On the blocking pool, and it is not superstition: this route is polled every three seconds,
       most of these roots are ordinary local folders answering in microseconds, and one of them on
       a disconnected network share is a `stat` that blocks for as long as the OS feels like. One
       such project would stall the executor thread this future is on, for every caller.
    */
    let mut entries = tokio::task::spawn_blocking(move || {
        summaries
            .into_iter()
            .map(|summary| RosterEntry {
                root_exists: summary
                    .project_root
                    .as_deref()
                    .map(|root| std::path::Path::new(root).is_dir()),
                summary,
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // The git remote, so another machine can tell it holds the same repository. A failed read leaves
    // `None`; it never fails the list.
    let lookups: Vec<_> = entries
        .iter()
        .map(
            |entry| match (&entry.summary.project_root, entry.root_exists) {
                (Some(root), Some(true)) => {
                    let root = root.clone();
                    Some(tokio::spawn(async move {
                        crate::central::origin::roster_origin(&root).await
                    }))
                }
                _ => None,
            },
        )
        .collect();
    for (entry, lookup) in entries.iter_mut().zip(lookups) {
        if let Some(lookup) = lookup {
            entry.summary.remote = lookup.await.ok().flatten();
        }
    }
    Ok(Json(entries))
}

/// Whether the history goes with the roster row.
///
/// A query, not a body, so a caller that sends nothing keeps everything.
#[derive(Deserialize)]
pub(super) struct RemoveProjectQuery {
    #[serde(default)]
    pub(super) forget_history: bool,
}

/// Take a project off the roster.
///
/// Nothing on the disk is touched, and no flag can make it so: deleting a folder has its own route.
pub(super) async fn delete_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<RemoveProjectQuery>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    match crate::project_exit::remove(&state.pool, &id, query.forget_history).await {
        Ok(crate::project_exit::Removed::Done { forgotten }) => {
            tracing::info!(project_id = %id, forgotten, "a project left the roster");
            if query.forget_history {
                // Forgetting deleted the project's settings rows; the snapshot still holds them.
                if let Err(error) = crate::settings::load(&state.pool).await {
                    tracing::warn!(project_id = %id, %error, "reloading the settings after a forget failed");
                }
            }
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(crate::project_exit::Removed::NotRegistered) => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "refusal": "not_registered" })),
        )),
        // 409 and not 423: the kill switch's `locked` is a standing decision, while this is work in
        // progress that clears itself. The detail names what holds it.
        Ok(crate::project_exit::Removed::Held(holds)) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "refusal": "in_flight",
                "detail": held_by(&holds),
                "holds": holds,
            })),
        )),
        // Only reachable with `forget_history`; the detail names the escape, not the constraint.
        Ok(crate::project_exit::Removed::Referenced) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "refusal": "history_referenced",
                "detail": "something outside this project still points at its history — \
                           removing it without forgetting works, and nothing was touched",
            })),
        )),
        Err(error) => {
            tracing::warn!(project_id = %id, %error, "removing a project failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "refusal": "internal" })),
            ))
        }
    }
}

const DEFAULT_REPAIR_LEASE_SECS: u64 = 30;
const MAX_REPAIR_LEASE_SECS: u64 = 600;

#[derive(Deserialize)]
pub(super) struct RepairRequest {
    pub(super) project_root: String,
}

#[derive(Deserialize)]
pub(super) struct RepairBeginRequest {
    #[serde(default)]
    pub(super) lease_secs: Option<u64>,
}

#[derive(serde::Serialize)]
pub(super) struct RepairAnswer {
    pub(super) project_id: String,
    pub(super) project_root: String,
    pub(super) previous_root: Option<String>,
}

#[derive(serde::Serialize)]
pub(super) struct RepairBeginAnswer {
    pub(super) project_id: String,
    pub(super) lease_secs: u64,
}

fn repair_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

async fn repair_project_exists(
    state: &AppState,
    id: &str,
) -> Result<bool, (StatusCode, Json<serde_json::Value>)> {
    sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM autopilot_state WHERE project_id = ?)",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await
    .map(|exists| exists != 0)
    .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
}

/// Points an existing roster entry at the main checkout that now contains it.
pub(super) async fn post_project_repair(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RepairRequest>,
) -> Result<Json<RepairAnswer>, (StatusCode, Json<serde_json::Value>)> {
    if !crate::project::state::valid_id(&id) {
        return Err(refusal(StatusCode::UNPROCESSABLE_ENTITY, "bad_project_id"));
    }
    if !repair_project_exists(&state, &id).await? {
        return Err(refusal(StatusCode::NOT_FOUND, "unknown_project"));
    }
    if crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
    {
        return Err(refusal(StatusCode::LOCKED, "kill_switch"));
    }

    let named = std::path::PathBuf::from(body.project_root);
    if !named.is_absolute() {
        return Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "path_not_absolute",
        ));
    }
    let canonical = tokio::fs::canonicalize(&named)
        .await
        .map_err(|_| refusal(StatusCode::NOT_FOUND, "no_such_path"))?;
    let deadline = std::time::Instant::now() + DETECT_GIT_BUDGET;
    crate::execution::git_exec::repo_key(&canonical, deadline)
        .await
        .map_err(|detail| {
            refusal_with_detail(StatusCode::UNPROCESSABLE_ENTITY, "not_a_checkout", detail)
        })?;
    if tokio::fs::metadata(canonical.join(".git"))
        .await
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_the_main_checkout",
        ));
    }

    let project_root = crate::execution::git_exec::without_verbatim_prefix(&canonical)
        .to_string_lossy()
        .into_owned();
    let previous_root: Option<String> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(&id)
            .fetch_one(&state.pool)
            .await
            .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
    sqlx::query("UPDATE autopilot_state SET project_root = ? WHERE project_id = ?")
        .bind(&project_root)
        .bind(&id)
        .execute(&state.pool)
        .await
        .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;
    sqlx::query("DELETE FROM project_repair_leases WHERE singleton = 1")
        .execute(&state.pool)
        .await
        .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;

    Ok(Json(RepairAnswer {
        project_id: id,
        project_root,
        previous_root,
    }))
}

/// Starts the finite daemon-wide repair hand-off before a caller moves a checkout.
pub(super) async fn post_project_repair_begin(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RepairBeginRequest>,
) -> Result<Json<RepairBeginAnswer>, (StatusCode, Json<serde_json::Value>)> {
    if !crate::project::state::valid_id(&id) {
        return Err(refusal(StatusCode::UNPROCESSABLE_ENTITY, "bad_project_id"));
    }
    if !repair_project_exists(&state, &id).await? {
        return Err(refusal(StatusCode::NOT_FOUND, "unknown_project"));
    }
    if crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
    {
        return Err(refusal(StatusCode::LOCKED, "kill_switch"));
    }

    let lease_secs = body
        .lease_secs
        .unwrap_or(DEFAULT_REPAIR_LEASE_SECS)
        .clamp(1, MAX_REPAIR_LEASE_SECS);
    let expires_at_ms = repair_now_ms()
        .saturating_add(i64::try_from(lease_secs.saturating_mul(1_000)).unwrap_or(i64::MAX));
    sqlx::query(
        "INSERT INTO project_repair_leases (singleton, expires_at_ms) VALUES (1, ?) \
         ON CONFLICT(singleton) DO UPDATE SET expires_at_ms = excluded.expires_at_ms",
    )
    .bind(expires_at_ms)
    .execute(&state.pool)
    .await
    .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;

    Ok(Json(RepairBeginAnswer {
        project_id: id,
        lease_secs,
    }))
}

/// The remaining lease time, if a repair is still live. The query returns its connection before
/// the caller sleeps, which matters for the one-connection HTTP test pool.
pub(super) async fn live_repair_wait(
    pool: &sqlx::SqlitePool,
) -> Result<Option<std::time::Duration>, sqlx::Error> {
    let expires_at_ms: Option<i64> =
        sqlx::query_scalar("SELECT expires_at_ms FROM project_repair_leases WHERE singleton = 1")
            .fetch_optional(pool)
            .await?;
    Ok(expires_at_ms.and_then(|expires_at_ms| {
        let remaining_ms = expires_at_ms.saturating_sub(repair_now_ms());
        (remaining_ms > 0).then(|| std::time::Duration::from_millis(remaining_ms as u64))
    }))
}

/// A guard that would refuse, named so the screen can say it before anybody presses anything.
#[derive(serde::Serialize)]
pub(super) struct FolderBlock {
    pub(super) refusal: &'static str,
    pub(super) detail: String,
}

/// What deleting this project's folder would take, and whether it would be allowed at all.
///
/// Three separate fields: `only_here` is what would be lost for ever, `blocked` a standing refusal
/// about the path, `holds` work in flight that clears on its own.
#[derive(serde::Serialize)]
pub(super) struct FolderView {
    /// The recorded root, or `null` for a project nobody ever pointed anywhere.
    pub(super) root: Option<String>,
    /// Whether that folder is actually on this disk.
    pub(super) exists: bool,
    /// What is in there and nowhere else, or `null` for a folder git knows nothing about (the more
    /// serious answer).
    pub(super) only_here: Option<crate::inspect::OnlyHere>,
    pub(super) blocked: Option<FolderBlock>,
    pub(super) holds: crate::project_exit::Holds,
}

pub(super) async fn get_project_folder(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<FolderView>, StatusCode> {
    let recorded: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some(recorded) = recorded else {
        return Err(StatusCode::NOT_FOUND);
    };

    let blocked = match crate::project_exit::folder_check(&state.pool, &id, recorded.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        Ok(_) => None,
        Err(refusal) => Some(FolderBlock {
            refusal: refusal.code(),
            detail: refusal.detail(),
        }),
    };

    let record = crate::project_exit::record(&state.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    /*
       Two `git` subprocesses and a `stat`, on the blocking pool for the reason `get_projects` puts
       its own probe there: a project root on a disconnected network share blocks for as long as the
       operating system feels like, and this future is on an executor thread shared by every caller.
       Asked only when the folder is really there — git in a directory that does not exist answers
       with an error nobody would learn anything from.
    */
    let root = recorded.clone();
    let (exists, only_here) = tokio::task::spawn_blocking(move || match root {
        None => (false, None),
        Some(root) => {
            let path = std::path::Path::new(&root);
            if !path.is_dir() {
                return (false, None);
            }
            (true, crate::inspect::only_here(path).ok().flatten())
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(FolderView {
        root: recorded,
        exists,
        only_here,
        blocked,
        holds: record.holds,
    }))
}

/// Delete a project's folder, and take it off the roster.
///
/// The kill switch covers this: it is a person's action, but the largest thing the app can do, and
/// the switch means nothing changes right now.
pub(super) async fn delete_project_folder(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<RemoveProjectQuery>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    let halted = crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "refusal": "internal" })),
            )
        })?;
    if halted {
        return Err((
            StatusCode::LOCKED,
            Json(serde_json::json!({ "refusal": "kill_switch" })),
        ));
    }

    match crate::project_exit::delete_folder(&state.pool, &id, query.forget_history).await {
        Ok(crate::project_exit::Deleted::Done { forgotten }) => {
            tracing::info!(project_id = %id, forgotten, "a project's folder was deleted");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(crate::project_exit::Deleted::NotRegistered) => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "refusal": "not_registered" })),
        )),
        Ok(crate::project_exit::Deleted::Held(holds)) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "refusal": "in_flight",
                "detail": held_by(&holds),
                "holds": holds,
            })),
        )),
        Ok(crate::project_exit::Deleted::Refused(refusal)) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "refusal": refusal.code(),
                "detail": refusal.detail(),
            })),
        )),
        // `error` and not `warn`: the machine is left partway and needs a person.
        Ok(crate::project_exit::Deleted::Partial { root, error }) => {
            tracing::error!(project_id = %id, %root, %error, "a folder was only partly deleted");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "refusal": "partly_deleted",
                    "detail": format!(
                        "{id} is off the roster and {root} did not fully delete: {error}. \
                         What is left has to be removed by hand."
                    ),
                })),
            ))
        }
        Err(error) => {
            tracing::warn!(project_id = %id, %error, "deleting a project folder failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "refusal": "internal" })),
            ))
        }
    }
}

/// The refusal's sentence. Slots and worktrees are separate facts (a run can hold a slot before any
/// checkout, and a checkout can outlive its run), so both are named when both are non-zero.
pub(super) fn held_by(holds: &crate::project_exit::Holds) -> String {
    fn plural(count: i64, one: &str, many: &str) -> String {
        format!("{count} {}", if count == 1 { one } else { many })
    }

    let mut parts = Vec::new();
    if holds.slots > 0 {
        parts.push(format!(
            "{} still working here",
            plural(holds.slots, "slot", "slots")
        ));
    }
    if holds.worktrees > 0 {
        parts.push(format!(
            "{} still checked out",
            plural(holds.worktrees, "worktree", "worktrees")
        ));
    }
    format!("{} — nothing was removed", parts.join(" and "))
}

/// The four readings the project workspace leads with, in one answer.
///
/// One route: all four aggregate the same finished runs in the same window.
///
/// No 404 for a project with no root: unlike `ls` and `cat` this asks nothing of the disk, so a
/// project whose folder moved still has readings (`resolve_project_root` would refuse it).
pub(super) async fn get_project_readings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<WindowQuery>,
) -> Result<Json<crate::project::readings::Readings>, StatusCode> {
    let days = query
        .days
        .unwrap_or(crate::project::readings::DEFAULT_WINDOW_DAYS);
    crate::project::readings::readings(&state.pool, &id, days, chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "project readings failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// What `GET /projects/{id}/tests-map` answers: the state of the project's `nucleos.tests.yaml`
/// and, always, what this daemon would propose — beside a valid map too, so the owner can see
/// what a new build file would add.
#[derive(Debug, Serialize)]
pub(super) struct TestsMapView {
    /// `absent`, `invalid` or `valid`.
    pub(super) state: &'static str,
    pub(super) errors: Vec<String>,
    pub(super) groups: Vec<String>,
    pub(super) proposal: crate::detect::TestsMapProposal,
}

pub(super) fn tests_map_view(root: &std::path::Path) -> TestsMapView {
    let (state, errors, groups) = match crate::tests_map::load(root) {
        crate::tests_map::MapState::Absent => ("absent", Vec::new(), Vec::new()),
        crate::tests_map::MapState::Invalid(errors) => ("invalid", errors, Vec::new()),
        crate::tests_map::MapState::Valid(map) => {
            ("valid", Vec::new(), map.tests.groups.into_keys().collect())
        }
    };
    TestsMapView {
        state,
        errors,
        groups,
        proposal: crate::detect::propose_tests_map(root),
    }
}

pub(super) async fn get_project_tests_map(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<TestsMapView>, StatusCode> {
    let root = resolve_project_root(&state, &id).await?;
    tokio::task::spawn_blocking(move || tests_map_view(&root))
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// One row of the write boundary, as the page draws it.
///
/// Owned strings, because an installed workflow's rows are read off its manifest per project.
///
/// `writable` is served so the page never infers it from `owner`, which is only a name.
#[derive(serde::Serialize)]
pub(super) struct ClaimView {
    /// The row's identity. Relative to `home`.
    pub(super) path: String,
    /// `state` for a file in `~/.nucleos/projects/<id>/`, `project` for one in the project's folder.
    pub(super) home: &'static str,
    /// What a person is shown, e.g. `~/.nucleos/projects/<id>/autopilot.yaml` for a state file.
    pub(super) display: String,
    pub(super) owner: String,
    pub(super) what: String,
    pub(super) writable: bool,
}

/// Which files in this project the app is the legitimate author of.
///
/// Served so only `ownership.rs` decides the boundary and the page cannot drift from it.
///
/// The root is resolved though the table does not depend on it: a project with no folder answers
/// 404, not an empty list that would read as nothing fenced.
pub(super) async fn get_project_ownership(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<ClaimView>>, StatusCode> {
    let root = resolve_project_root(&state, &id).await?;
    let claims = claims_for_project(&state, &id, root).await?;
    Ok(Json(
        claims
            .into_iter()
            .map(|claim| ClaimView {
                writable: claim.validate.is_some(),
                home: match claim.home {
                    crate::ownership::Home::State => "state",
                    crate::ownership::Home::Project => "project",
                },
                display: claim.display(&id),
                path: claim.path.into_owned(),
                owner: claim.owner.into_owned(),
                what: claim.what.into_owned(),
            })
            .collect(),
    ))
}

/* ------------------------------------------------------------- onboarding -- */

#[derive(Deserialize)]
pub(super) struct OnboardingQuery {
    /// The folder to read for a project with no root on record yet. Absent means the root on record.
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct OnboardRequest {
    /// As [`OnboardingQuery::root`].
    #[serde(default)]
    pub(super) project_root: Option<String>,
    /// The gate command a person confirmed. Absent, null or blank leaves the rules as they are.
    #[serde(default)]
    pub(super) gate_command: Option<String>,
}

/// What a person reads before onboarding a project, and what they read after.
#[derive(Serialize)]
pub(super) struct OnboardingView {
    pub(super) project_id: String,
    pub(super) root: String,
    /// The marker, when the project was onboarded; `null` when it was not.
    pub(super) onboarded: Option<crate::onboarding::Marker>,
    /// Where the marker is, as a person is shown it.
    pub(super) marker_path: String,
    pub(super) harnesses: Vec<crate::detect::Harness>,
    /// The gate this app would propose from the folder (`detect::propose_gate`).
    pub(super) proposed_gate: Option<crate::detect::GateProposal>,
    /// The gate the project's rules already name, so onboarding again does not swap it for a guess.
    pub(super) configured_gate: Option<String>,
    /// Whether this daemon's classifier hook is wired at the root right now.
    pub(super) hook_wired: bool,
}

/// The folder onboarding is about: the one the request names, or the one on record.
///
/// A named folder is held to what `GET /projects/detect` requires: absolute, present, a folder.
pub(super) async fn onboarding_root(
    state: &AppState,
    id: &str,
    named: Option<String>,
) -> Result<PathBuf, (StatusCode, Json<serde_json::Value>)> {
    let Some(named) = named
        .map(|root| root.trim().to_string())
        .filter(|root| !root.is_empty())
    else {
        return resolve_project_root(state, id)
            .await
            .map_err(|status| refusal(status, "no_project_root"));
    };
    let root = PathBuf::from(named);
    if !root.is_absolute() {
        return Err(refusal(StatusCode::BAD_REQUEST, "not_absolute"));
    }
    match tokio::fs::metadata(&root).await {
        Ok(meta) if meta.is_dir() => Ok(root),
        Ok(_) => Err(refusal(StatusCode::UNPROCESSABLE_ENTITY, "not_a_folder")),
        Err(_) => Err(refusal(StatusCode::NOT_FOUND, "no_such_folder")),
    }
}

pub(super) async fn onboarding_view(
    state: &AppState,
    id: &str,
    root: PathBuf,
) -> Result<OnboardingView, (StatusCode, Json<serde_json::Value>)> {
    let machine_root = machine_config_root(state)?;
    let project_id = id.to_string();
    tokio::task::spawn_blocking(move || {
        let found = crate::detect::inspect_folder(&root);
        // Stored rules that cannot be read have no gate this can name; the POST refuses them by name.
        let configured_gate = crate::project::rules::autopilot(&project_id)
            .ok()
            .and_then(|rules| rules.gate_command);
        OnboardingView {
            onboarded: crate::onboarding::read_marker(Some(&machine_root), &project_id),
            marker_path: crate::project::state::display_path(
                &project_id,
                crate::onboarding::MARKER_FILE,
            ),
            harnesses: found.harnesses,
            proposed_gate: found.gate,
            configured_gate,
            hook_wired: crate::governance::autopilot::classifier_hook_is_wired(&root),
            root: root.to_string_lossy().into_owned(),
            project_id,
        }
    })
    .await
    .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
}

/// What onboarding would find and propose, and whether it already happened.
///
/// Reads and proposes; nothing is stored until the POST. Admin's by default-deny, as is
/// `GET /projects/{id}/rules`, which serves the same gate.
pub(super) async fn get_project_onboarding(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<OnboardingQuery>,
) -> Result<Json<OnboardingView>, (StatusCode, Json<serde_json::Value>)> {
    project_state_dir(&state, &id)?;
    let root = onboarding_root(&state, &id, query.root).await?;
    onboarding_view(&state, &id, root).await.map(Json)
}

/// Onboards a project to NucleOS, with the gate command a person confirmed. Idempotent.
///
/// The act is `onboarding::onboard`'s: check the gate, detect the harnesses, install the hook with
/// `wire_classifier_hook`, store `gate_command` in the project's `autopilot` settings document and
/// write the marker last.
///
/// **In no table in `auth.rs`, so Admin's by default-deny**: it sets what green means and writes an
/// executable hook into a folder. The folder may be named in the body because a project being
/// brought in has no folder on record yet.
///
/// **Kill-switch checked first**, like `PUT /settings/{scope}/{name}`: both are governance writes,
/// so an engaged stop refuses before either the gate or the hook lands.
///
/// Refusals, all `{refusal, detail?}`: `kill_switch` (423) first, then the root's
/// (`no_project_root`, `not_absolute`, `no_such_folder`, `not_a_folder`), the state directory's
/// (`no_machine_root`, `bad_project_id`), then `invalid_gate` and `rules_unreadable` (422, with the
/// reason) before anything is written, and `hook_unwritable` (409, with the reason) for a
/// `.claude/settings.json` this cannot parse.
pub(super) async fn post_project_onboard(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<OnboardRequest>,
) -> Result<Json<OnboardingView>, (StatusCode, Json<serde_json::Value>)> {
    // Unreadable reads as engaged: a stop nobody can ask about may not be assumed off.
    if crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
    {
        return Err(refusal(StatusCode::LOCKED, "kill_switch"));
    }

    project_state_dir(&state, &id)?;
    let machine_root = machine_config_root(&state)?;
    let root = onboarding_root(&state, &id, body.project_root).await?;
    // Asked before onboarding writes anything: no roster row means a new project, and only a new
    // one gets the default workflow. An unreadable roster reads as rostered, since pinning is the
    // answer that changes something.
    let rostered =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM autopilot_state WHERE project_id = ?")
            .bind(&id)
            .fetch_one(&state.pool)
            .await
            .map(|rows| rows > 0)
            .unwrap_or(true);
    let home = machine_root.clone();
    let gate = body
        .gate_command
        .map(|command| command.trim().to_string())
        .filter(|command| !command.is_empty());

    let now = chrono::Utc::now().to_rfc3339();
    crate::onboarding::onboard(
        &state.pool,
        &machine_root,
        &id,
        &root,
        gate.as_deref(),
        &now,
    )
    .await
    .map_err(|error| match error {
        crate::onboarding::OnboardError::BadId => {
            refusal(StatusCode::UNPROCESSABLE_ENTITY, "bad_project_id")
        }
        crate::onboarding::OnboardError::Gate(detail) => {
            refusal_with_detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_gate", detail)
        }
        crate::onboarding::OnboardError::Rules(detail) => {
            refusal_with_detail(StatusCode::UNPROCESSABLE_ENTITY, "rules_unreadable", detail)
        }
        crate::onboarding::OnboardError::Hook(detail) => {
            refusal_with_detail(StatusCode::CONFLICT, "hook_unwritable", detail)
        }
        crate::onboarding::OnboardError::Io(error) => {
            tracing::warn!(%error, project_id = %id, "onboarding a project failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        }
    })?;

    #[cfg(windows)]
    grant_sandbox_objects(sandbox_data_dir(), root.clone()).await;

    let summary = match &gate {
        Some(command) => format!(
            "onboarded at {}: classifier hook installed, gate command confirmed as `{command}`",
            root.display()
        ),
        None => format!(
            "onboarded at {}: classifier hook installed, no gate command confirmed",
            root.display()
        ),
    };
    // After the act, logging loudly on failure. The kind is a literal, not `onboarding::FEED_KIND`,
    // because the shell's completeness test reads feed kinds from this source; a test below holds
    // the two equal.
    if let Err(error) = feed::append(
        &state.pool,
        Some(&id),
        "project_onboarded",
        &summary,
        None,
        None,
    )
    .await
    {
        tracing::error!(
            %error,
            project_id = %id,
            "a project was onboarded and its feed line was not recorded"
        );
    }
    if !rostered && let Some(library) = state.workflow_library.clone() {
        pin_default_workflow(&state, &id, &root, home, library).await;
    }

    onboarding_view(&state, &id, root).await.map(Json)
}

/// The data directory holding the sandbox install list. None in tests, so that a test onboarding a
/// temporary project never reads or writes the real list of the machine it runs on.
#[cfg(windows)]
fn sandbox_data_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::data_dir::data_dir()
        .map_err(|error| tracing::warn!(%error, "sandbox grant skipped: no data directory"))
        .ok()
}

/// Lets the sandbox group read a newly registered project's `.git\objects`
/// (`sandbox::grant_project_objects`, which does nothing when the sandbox is not installed). A
/// failure is logged and never fails the registration.
#[cfg(windows)]
async fn grant_sandbox_objects(data_dir: Option<PathBuf>, root: PathBuf) {
    // The install list has no lock of its own, so two registrations must not write it at once.
    static INSTALL_LIST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    let Some(data_dir) = data_dir else {
        return;
    };
    let granted = tokio::task::spawn_blocking(move || {
        let _guard = INSTALL_LIST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::sandbox::grant_project_objects(&data_dir, &root)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error)));
    if let Err(error) = granted {
        tracing::warn!(%error, "the sandbox grant on a project's git objects was not added");
    }
}

/// Pin the default workflow for a project being brought in, place its files in the project, and
/// say so in the feed.
///
/// Never fails the onboarding: the workflow is a default on top of the hook and gate, and a
/// placement failure is reported in the feed line (`materialize_after_pin`).
pub(super) async fn pin_default_workflow(
    state: &AppState,
    id: &str,
    root: &std::path::Path,
    machine_root: PathBuf,
    library: PathBuf,
) {
    let pinned = async {
        let Some(bundle) =
            crate::onboarding::pin_default_workflow(&state.pool, &machine_root, &library, id)
                .await?
        else {
            return Ok(None);
        };
        let state_dir = crate::project::state::dir(&machine_root, id)
            .ok_or_else(|| format!("`{id}` cannot name a state directory"))?;
        let placed =
            super::workflows::materialize_after_pin(root, id, &state_dir, &library, &bundle.name)
                .await;
        Ok::<_, String>(Some((bundle, placed)))
    }
    .await;
    match pinned {
        Ok(Some((bundle, placed))) => {
            super::workflows::workflow_feed(
                state,
                id,
                &format!(
                    "{}@{} pinned by default for a new project{placed}",
                    bundle.name, bundle.version
                ),
            )
            .await
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, project_id = %id, "the default workflow was not pinned")
        }
    }
}

#[derive(Deserialize)]
pub(super) struct DetectQuery {
    /// An absolute path to a folder.
    pub(super) path: String,
}

/// What is already in a folder somebody is about to add.
///
/// Reports history, commands and written-down ways of working so the wizard can propose.
///
/// The git half runs even for a non-repository: `is_git` is a finding, not a refusal.
///
/// In no scope table: it reads a path nobody has vouched for, so default-deny leaves it to the
/// key of the person at the machine.
pub(super) async fn get_project_detect(
    State(state): State<AppState>,
    Query(query): Query<DetectQuery>,
) -> Result<Json<crate::detect::Detected>, (StatusCode, Json<serde_json::Value>)> {
    let root = std::path::PathBuf::from(query.path.trim());
    if !root.is_absolute() {
        return Err(refusal(StatusCode::BAD_REQUEST, "not_absolute"));
    }

    let canonical = tokio::fs::canonicalize(&root)
        .await
        .map_err(|_| refusal(StatusCode::NOT_FOUND, "no_such_folder"))?;
    if !canonical.is_dir() {
        return Err(refusal(StatusCode::UNPROCESSABLE_ENTITY, "not_a_folder"));
    }
    // The `root` handed back is the one the shell registers, so it is the plain spelling git can
    // use; `canonical` stays for the comparison with the roots already kept, which it canonicalises.
    let root = crate::execution::git_exec::without_verbatim_prefix(&canonical);

    let looking = root.clone();
    let mut found = tokio::task::spawn_blocking(move || crate::detect::inspect_folder(&looking))
        .await
        .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?;

    if found.is_git {
        let deadline = std::time::Instant::now() + DETECT_GIT_BUDGET;
        found.branch = crate::execution::git_exec::current_branch(&root, deadline)
            .await
            .ok();
        let (remote, head) = crate::execution::git_exec::origin_and_head(&root, deadline).await;
        found.remote = remote;
        found.head = head;
    }

    // Not visible from the folder; prevents adding one project twice under two names.
    found.taken_by = already_registered(&state, &canonical).await;
    Ok(Json(found))
}

/// A project this daemon already keeps at this folder, if any.
///
/// Compared after canonicalising both sides: the stored root is whatever string was registered
/// (trailing slash, Windows case, junction).
pub(super) async fn already_registered(state: &AppState, root: &std::path::Path) -> Option<String> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT project_id, project_root FROM autopilot_state")
            .fetch_all(&state.pool)
            .await
            .ok()?;

    for (project_id, stored) in rows {
        let Some(stored) = stored else { continue };
        let Ok(stored) = tokio::fs::canonicalize(&stored).await else {
            continue;
        };
        if stored == root {
            return Some(project_id);
        }
    }
    None
}

/// What `POST /projects/{id}/judge` accepts. A null brain switches the judge off.
#[derive(serde::Deserialize)]
pub(super) struct JudgeRequest {
    /// `local` or `openrouter`. Null means nobody answers but a person.
    pub(super) brain: Option<String>,
    /// Which model, when a brain is named. Null means that brain's configured one.
    ///
    /// A choice id from `GET /assistant/models`, checked against that list and the brain beside it:
    /// an unservable judge is indistinguishable from no judge, so a wrong name would fail silently.
    pub(super) model: Option<String>,
}

/// Names this project's judge, or switches it off.
///
/// Both the brain and the model are checked against something real: an unservable model makes
/// `judge_for` return `None`, which looks the same as having no judge.
///
/// `Brain::from_wire` folds anything unparseable to `Cloud`, which `declare_judge` refuses with a
/// misleading reason, so an unknown word is refused here as such. A literal `cloud` is passed
/// through, and `declare_judge` owns the reason it cannot judge.
pub(super) async fn post_project_judge(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<JudgeRequest>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let brain = match body.brain.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(named) => {
            let route = crate::chats::Brain::from_wire(named);
            if route == crate::chats::Brain::Cloud && named != crate::chats::Brain::Cloud.as_str() {
                return Err(unusable_judge(format!(
                    "`{named}` is not a route this daemon has; a judge is `local` or `openrouter`"
                )));
            }
            Some(route)
        }
    };

    if let Some(model) = body.model.as_deref() {
        within_length("model", model)?;
    }
    // Blank is nothing, not a name: NULL already means "that brain's configured model".
    let model = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());

    // Only when a brain was named: `brain: null` is the switch-off and `declare_judge` drops the model.
    if let (Some(named), Some(model)) = (brain, model) {
        match chosen_brain(&state, model, Asking::Daemon).await {
            Ok(route) if route == named => {}
            Ok(route) => {
                return Err(unusable_judge(format!(
                    "`{model}` is answered by the {} route, not {}",
                    route.as_str(),
                    named.as_str()
                )));
            }
            Err(BrainRefusal::UnknownModel) => {
                return Err(unusable_judge(format!(
                    "nothing on this daemon's model menu is called `{model}`"
                )));
            }
            // `can_serve`'s own words: a local model not pulled, or a hosted one with no key stored.
            Err(BrainRefusal::CannotServe(why)) => return Err(unusable_judge(why)),
        }
    }

    crate::project::policy::declare_judge(&state.pool, &id, brain, model)
        .await
        .map_err(unusable_judge)?;

    Ok(StatusCode::NO_CONTENT)
}

/// The one refusal this route gives, so its three callers cannot spell the code three ways.
pub(super) fn unusable_judge(detail: String) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({ "refusal": "unusable_judge", "detail": detail })),
    )
}

/// Puts the project back on the default judge.
///
/// 404 when there was no row, off `rows_affected` as in `delete_project_land_target`: a project
/// that never named a judge is already on the default.
pub(super) async fn delete_project_judge(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let cleared = crate::project::policy::clear_judge(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "clearing a project judge failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;

    if cleared {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(refusal(StatusCode::NOT_FOUND, "no_judge"))
    }
}

#[cfg(all(test, windows))]
mod sandbox_grant_tests {
    use super::*;

    /// A temporary data directory records no install, so no access entry is touched and nothing is
    /// written to the list.
    #[tokio::test]
    async fn the_registration_grant_writes_nothing_without_an_install() {
        let data = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".git").join("objects")).unwrap();

        grant_sandbox_objects(
            Some(data.path().to_path_buf()),
            project.path().to_path_buf(),
        )
        .await;

        assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
    }
}
