//! Declared git and GitHub operations and land targets (`/projects/{id}/git-ops`, `/github-ops`, `/land-targets`, `/github/*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/projects/{id}/github-ops",
            get(get_project_github_ops)
                .post(post_project_github_op)
                .delete(delete_project_github_op),
        )
        // The git queue's declarable set, shaped like the GitHub one with `vcs::GIT_OP_KINDS`; there
        // is no ceiling to intersect, so every kind is declarable (`GET /vcs/declarable-ops`).
        .route(
            "/projects/{id}/git-ops",
            get(get_project_git_ops)
                .post(post_project_git_op)
                .delete(delete_project_git_op),
        )
        .route(
            "/projects/{id}/land-targets",
            get(get_project_land_targets)
                .post(post_project_land_target)
                .delete(delete_project_land_target),
        )
        // Which repository on GitHub this project is. Its own route, in no scope table
        // (`the_repository_a_project_points_at_is_in_no_scope_table`): hanging it off a
        // `READ_ONLY_ROUTES` read such as the roster or `/branches` would disclose it to every
        // read-only key, and the roster is polled every three seconds while this spawns git.
        .route("/projects/{id}/github-repo", get(get_project_github_repo))
        // Admin-only by construction: absent from both scope tables in `auth.rs` because it leaves
        // the machine, as `POST /email/send` does. Being unreachable by a `Scope::Run`, it is not a
        // second door for the agent; the read/act partition is held by the parameter types at the
        // tool boundary, not the transport.
        .route("/github/requests", post(submit_github_request))
        // The catalogue `POST /projects/{id}/github-ops` validates against. Machine-wide, so it hangs
        // off no project: the set depends on the build, not the project.
        //
        // In no scope table either, but not for `/github/requests`' reason: it discloses nothing
        // project-specific, but a key that cannot read what a project declared has no use for the
        // list of what may be declared, and the list would be a map of capability names to try.
        // `the_declarable_ops_catalogue_is_in_no_scope_table` pins it.
        .route("/github/declarable-ops", get(get_declarable_github_ops))
}

/// Every operation kind a project may declare: the ops this núcleo can actually build, narrowed to
/// what the two compiled ceilings admit.
///
/// The derivation lives in `github.rs`: `Policy::for_project` narrows stored rows against the same
/// set at decision time, so the two sides must not hold separate spellings of it.
///
/// - **`api_read` is refused**: it is outside `ACTION_CEILING` (not even `~/.nucleos/github.yaml`
///   can turn it on), so declaring it would be a way round the ceiling.
/// - **`run_logs` is refused**, though a `ReadOp` whose prefix the ceiling admits: its argv carries
///   `--log`, which is in `REFUSED_READ_FLAGS` (see `declarable_read_ops`).
pub(super) fn declarable_github_ops() -> Vec<&'static str> {
    crate::integrations::github::declarable_ops()
}

/// One GitHub operation this núcleo can build, and where it stands against the ceilings.
///
/// Every operation carries a flag, not only the admitted names: `declarable: false` lets a page
/// show an operation that exists but is refused here (such as `api_read`, outside
/// `ACTION_CEILING`) without drawing a control for it. A row per operation, as in `ShellRuleView`.
#[derive(serde::Serialize)]
pub(super) struct DeclarableOpView {
    pub(super) kind: &'static str,
    pub(super) half: &'static str,
    pub(super) declarable: bool,
}

/// Every GitHub operation kind, and whether a project may declare it.
///
/// Lets a picker read the set `post_project_github_op` validates against instead of hardcoding it.
/// No project id and no roster check: the answer is compiled in, so it cannot fail and returns
/// `Json`, not `Result`.
pub(super) async fn get_declarable_github_ops() -> Json<Vec<DeclarableOpView>> {
    Json(
        crate::integrations::github::every_op()
            .into_iter()
            .map(|standing| DeclarableOpView {
                kind: standing.kind,
                half: standing.half,
                declarable: standing.declarable,
            })
            .collect(),
    )
}

/// What the GitHub manager may do on this project's remote without asking.
///
/// `try_github_ops` and not `github_ops`: for a display, `[]` must mean "nothing declared", not a
/// swallowed read failure.
pub(super) async fn get_project_github_ops(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<String>>, StatusCode> {
    crate::project::policy::try_github_ops(&state.pool, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading a project's github ops failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Which repository on GitHub this project is.
///
/// The door onto `github::project_repo`, which maps a rostered project to its repository.
///
/// **A 200 for every state but a project nobody has heard of.** No folder, a moved folder, a folder
/// git does not know, no `origin`, and a non-GitHub remote are five ordinary, distinguishable
/// states, not failures.
pub(super) async fn get_project_github_repo(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::integrations::github::ProjectRepo>, StatusCode> {
    let deadline = std::time::Instant::now() + DETECT_GIT_BUDGET;
    match crate::integrations::github::project_repo(&state.pool, &id, deadline).await {
        Ok(Some(found)) => Ok(Json(found)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, project_id = %id, "resolving a project's repository failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GithubOpTarget {
    pub(super) op_kind: String,
}

/// Refuses a blank op kind before anything else can name it.
///
/// Its own refusal, since `undeclarable_op`'s message would name the empty string.
pub(super) fn named_op_kind(op_kind: &str) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if op_kind.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "empty_op_kind",
                "detail": "a github declaration has to name an operation",
            })),
        ));
    }
    Ok(())
}

/// Grants one GitHub operation to this project without asking.
///
/// **Idempotent**: `declare_github_op`'s `ON CONFLICT (project_id, op_kind) DO NOTHING` leaves the
/// first row and its `created_at` alone;
/// `github_ops_and_land_targets_round_trip_and_forget` pins it.
///
/// Gated by the emergency stop, since this widens immediately, as an `allow` does (see
/// `declaration_halted`). The refusal lists what would have been accepted.
///
/// **A declared action is recorded but inert today, and accepted anyway.** The acting half is only
/// consulted by `github::submit`, which reads the machine default because `POST /github/requests`
/// carries no project, so `pr_create` returns 204 and changes no verdict (see
/// `Policy::for_project`). Inert is the safe direction; the page must say so beside it.
pub(super) async fn post_project_github_op(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GithubOpTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    declaration_halted(&state, &id).await?;
    project_is_on_the_roster(&state, &id).await?;

    let op_kind = body.op_kind.trim();
    within_length("op kind", op_kind)?;
    named_op_kind(op_kind)?;

    let declarable = declarable_github_ops();
    if !declarable.contains(&op_kind) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "undeclarable_op",
                "detail": format!(
                    "`{op_kind}` is not an operation a project may declare; the ceilings admit: {}",
                    declarable.join(", ")
                ),
            })),
        ));
    }

    crate::project::policy::declare_github_op(&state.pool, &id, op_kind)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "declaring a project github op failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// Withdraws one GitHub operation. 404 when it was never declared, taken from the DELETE's
/// `rows_affected`: a presence check through `github_ops` would read an unreadable table as empty
/// and claim it was never declared while the row stands.
///
/// No kill switch and no declarability check: withdrawing narrows, and an operation stored before
/// the ceilings moved must stay removable.
pub(super) async fn delete_project_github_op(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GithubOpTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let op_kind = body.op_kind.trim();
    within_length("op kind", op_kind)?;
    named_op_kind(op_kind)?;

    let forgotten = crate::project::policy::forget_github_op(&state.pool, &id, op_kind)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "forgetting a project github op failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;
    if !forgotten {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "refusal": "no_such_op",
                "detail": format!("{id} has not declared `{op_kind}`"),
            })),
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// What the shared git queue may do on this project's repository, for an autonomous run, without
/// asking.
///
/// `try_git_ops` and not `git_ops`, for `get_project_github_ops`'s reason.
pub(super) async fn get_project_git_ops(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<serde_json::Value>>, StatusCode> {
    // A plain name for an unrestricted declaration (the shape the shell reads), and an object
    // carrying `roles` / `max_depth` only for one that names who it covers.
    crate::project::policy::try_git_ops(&state.pool, &id)
        .await
        .map(|ops| {
            Json(
                ops.into_iter()
                    .map(|(op_kind, permission)| {
                        if permission == crate::role_policy::Permission::default() {
                            serde_json::Value::String(op_kind)
                        } else {
                            let mut entry = serde_json::json!({ "op_kind": op_kind });
                            if let Some(roles) = &permission.roles {
                                entry["roles"] = serde_json::json!(roles);
                            }
                            if let Some(depth) = permission.max_depth {
                                entry["max_depth"] = serde_json::json!(depth);
                            }
                            entry
                        }
                    })
                    .collect(),
            )
        })
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading a project's git ops failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitOpTarget {
    pub(super) op_kind: String,
    /// Roles the declaration covers. Absent means every role. Used by declare only.
    #[serde(default)]
    pub(super) roles: Option<Vec<crate::role_policy::Role>>,
    /// Deepest tree level the declaration covers. Absent means no limit. Used by declare only.
    #[serde(default)]
    pub(super) max_depth: Option<i64>,
}

/// Refuses a blank op kind, worded for git rather than GitHub (see `named_op_kind`).
pub(super) fn named_git_op_kind(
    op_kind: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if op_kind.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "empty_op_kind",
                "detail": "a git declaration has to name an operation",
            })),
        ));
    }
    Ok(())
}

/// Grants one git operation to this project's autonomous runs without asking.
///
/// The git twin of `post_project_github_op`, with the same check order: emergency stop (this
/// widens), roster, length cap, blank kind, catalogue. Unlike its sibling it is never inert:
/// `GIT_OP_KINDS` is exactly what the shared git queue consults.
pub(super) async fn post_project_git_op(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GitOpTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    declaration_halted(&state, &id).await?;
    project_is_on_the_roster(&state, &id).await?;

    let op_kind = body.op_kind.trim();
    within_length("op kind", op_kind)?;
    named_git_op_kind(op_kind)?;

    if !vcs::GIT_OP_KINDS.contains(&op_kind) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "undeclarable_op",
                "detail": format!(
                    "`{op_kind}` is not an operation a project may declare; the queue admits: {}",
                    vcs::GIT_OP_KINDS.join(", ")
                ),
            })),
        ));
    }

    if body.max_depth.is_some_and(|depth| depth < 0) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "invalid",
                "detail": "max_depth cannot be negative",
            })),
        ));
    }

    let permission = crate::role_policy::Permission {
        roles: body.roles.clone(),
        max_depth: body.max_depth,
    };
    crate::project::policy::declare_git_op_with(&state.pool, &id, op_kind, &permission)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "declaring a project git op failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// Withdraws one git operation. 404 when it was never declared, off `rows_affected` (see
/// `delete_project_github_op`). No kill switch: withdrawing narrows.
pub(super) async fn delete_project_git_op(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<GitOpTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let op_kind = body.op_kind.trim();
    within_length("op kind", op_kind)?;
    named_git_op_kind(op_kind)?;

    let forgotten = crate::project::policy::forget_git_op(&state.pool, &id, op_kind)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "forgetting a project git op failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;
    if !forgotten {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "refusal": "no_such_op",
                "detail": format!("{id} has not declared `{op_kind}`"),
            })),
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Everywhere a `--land` may be sent in this project: the integration branch, and the extra targets.
///
/// Both halves come from this one route, which owns "where a landing may be sent": the page must not
/// guess the integration branch from `/branches` (the checked-out branch), which can differ from the
/// one `land::resolve_target` admits.
///
/// `integration_branch_reading` and not `integration_branch`: the latter records a derived default,
/// so opening a page would pin the project's integration branch.
///
/// `try_land_targets` for `get_project_github_ops`' reason.
pub(super) async fn get_project_land_targets(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<LandingView>, StatusCode> {
    let targets = crate::project::policy::try_land_targets(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading a project's land targets failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    let deadline = std::time::Instant::now() + DETECT_GIT_BUDGET;
    let integration = crate::execution::land::integration_branch_reading(
        &state.pool,
        &id,
        deadline,
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error, project_id = %id, "reading a project's integration branch failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(LandingView {
        integration,
        targets,
    }))
}

/// Where this project's work lands: the default, and the alternatives it admits.
///
/// The two are not a list: the integration branch is admissible with no row, and folding it into
/// `targets` would make it look closable.
#[derive(Serialize)]
pub(super) struct LandingView {
    pub(super) integration: crate::execution::land::IntegrationBranch,
    pub(super) targets: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LandTargetTarget {
    pub(super) branch: String,
}

/// Opens one more landing target for this project.
///
/// **A branch that does not exist yet is accepted, deliberately.** Existence is checked at landing
/// by `land::resolve_target`; the branch is often made by the run that will land into it.
///
/// The name is checked here with `vcs::Branch::new`, which is `argv_safe` (no empty name, leading
/// `-`, whitespace or control characters) and not a ref-name validator, so `..dots.lock` passes and
/// git rejects it at landing; this route spawns no `git check-ref-format`.
///
/// Idempotent by `declare_land_target`'s `ON CONFLICT (project_id, branch) DO NOTHING`. Not gated
/// by the emergency stop: a target binds nothing until a landing, which the queue's stop governs.
pub(super) async fn post_project_land_target(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<LandTargetTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let branch = body.branch.trim();
    within_length("branch", branch)?;
    // `Branch::new` refuses an empty name itself.
    let branch = crate::execution::vcs::Branch::new(branch).map_err(|why| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "unusable_branch",
                "detail": why,
            })),
        )
    })?;

    crate::project::policy::check_land_target_entry(branch.as_str()).map_err(|why| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "unusable_branch",
                "detail": why,
            })),
        )
    })?;

    crate::project::policy::declare_land_target(&state.pool, &id, branch.as_str())
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "declaring a project land target failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// Closes one landing target. 404 when it was never open, off `rows_affected` (see
/// `delete_project_github_op`); the integration branch needs no row, so naming it answers 404.
///
/// No `Branch::new` and no kill switch: closing narrows, and any stored target must be closable.
pub(super) async fn delete_project_land_target(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<LandTargetTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let branch = body.branch.trim();
    within_length("branch", branch)?;
    if branch.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "empty_branch",
                "detail": "a landing target has to name a branch",
            })),
        ));
    }

    let forgotten = crate::project::policy::forget_land_target(&state.pool, &id, branch)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "forgetting a project land target failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;
    if !forgotten {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "refusal": "no_such_target",
                "detail": format!("{id} has not declared `{branch}` as a landing target"),
            })),
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct GithubRequestBody {
    /// The operation, as data. Deserialized through `github`'s validating node types, so a dashed
    /// string is refused HERE rather than reaching an argv.
    pub(super) op: crate::integrations::github::Op,
}

/// A deliberate second refusal behind `auth.rs`: `POST /github/requests` is in no scope table, so
/// only the control token and an Admin key reach it, and this is an independent check at a place
/// that leaves the machine.
pub(super) fn github_caller_is_allowed(scope: &Scope) -> Result<(), StatusCode> {
    match scope {
        Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin) => Ok(()),
        Scope::Run(_)
        | Scope::Service(_)
        | Scope::TeamRun(_)
        | Scope::Assistant
        | Scope::ApiToken(_) => Err(StatusCode::FORBIDDEN),
    }
}

/// The one door both GitHub tools come through.
///
/// Runs inside `uncancellable` because it is two writes (publish to GitHub, then record a
/// proposal): a client disconnecting between them would leave a comment posted and unrecorded.
/// `uncancellable` is `tokio::spawn`, so the body owns everything it touches (`Send + 'static`); it
/// covers disconnection, not panic.
pub(super) async fn submit_github_request(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<GithubRequestBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    github_caller_is_allowed(&scope).map_err(|status| {
        (
            status,
            "reaching GitHub is the owner's, not a run's".to_owned(),
        )
    })?;
    let submitted = uncancellable(async move {
        crate::integrations::github::submit(&state.pool, &state.github, body.op).await
    })
    .await
    .map_err(|status| (status, "the github task did not finish".to_owned()))?;

    match submitted {
        Ok(crate::integrations::github::Submitted::Ran(outcome)) => Ok(Json(serde_json::json!({
            "status": "ran",
            "operation": outcome.kind,
            "exit_code": outcome.exit_code,
            "stdout": outcome.stdout,
            "output_tail": outcome.output_tail,
        }))),
        // 200 and not 202: the turn is not waiting for this and there is nothing to poll. What the
        // caller needs is the number a person will see beside it.
        Ok(crate::integrations::github::Submitted::Filed { proposal_id, kind }) => {
            Ok(Json(serde_json::json!({
                "status": "filed_for_approval",
                "operation": kind,
                "proposal_id": proposal_id,
                "detail": format!("filed for approval as #{proposal_id}; the turn continues"),
            })))
        }
        Err(failure) => Err((github_failure_status(&failure), failure.to_string())),
    }
}
