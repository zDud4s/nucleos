//! Runs, the vcs queue, worktrees and the feed (`/runs/*`, `/vcs/*`, `/worktrees`, `/feed`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/feed", get(get_feed))
        // Not a parameter on `/feed`, which answers the Telegram sidecar's newest-50 listing.
        .route("/feed/timeline", get(get_feed_timeline))
        .route("/feed/seen", get(get_feed_seen).post(post_feed_seen))
        .route(
            "/runs",
            get(get_runs)
                .post(runs::create_run_route)
                .layer(axum::middleware::from_fn(super::idempotency::guard)),
        )
        // The literal path coexists with `/runs/{id}`; static segments win in matchit.
        .route("/runs/awaiting-approval", get(list_awaiting_approval_runs))
        .route("/runs/{id}", get(get_run))
        // Reads no table: the tail lives in `AppState`, since `run_events` is only written when the
        // run ends.
        .route("/runs/{id}/tail", get(crate::execution::runs::get_run_tail))
        // Why it stopped: the run row plus, for a `gate` or `timeout` kind only, the preceding
        // `shadow_decisions`. Read-only; see `run_stop.rs`.
        .route("/runs/{id}/stop", get(crate::execution::runs::get_run_stop))
        // What the run changed against its merge-base with the project's target branch, and one
        // file's unified diff. Read-only; see `run_diff.rs`.
        .route(
            "/runs/{id}/diff",
            get(crate::execution::run_diff::get_run_diff),
        )
        .route(
            "/runs/{id}/diff/file",
            get(crate::execution::run_diff::get_run_diff_file),
        )
        .route("/runs/{id}/knowledge", get(get_run_knowledge))
        .route("/runs/{id}/cancel", post(cancel_run))
        .route(
            "/runs/{id}/message",
            post(post_run_message).delete(delete_run_message),
        )
        .route(
            "/vcs/requests",
            post(submit_vcs_request).get(list_vcs_requests),
        )
        // Apart from `/vcs/requests` because a worktree knows only where it stands, not a project.
        .route("/vcs/land", post(land_worktree))
        // One read: `/wait` blocks up to `vcs::DEFAULT_WAIT`, the bare route uses a zero deadline.
        .route("/vcs/requests/{id}", get(get_vcs_request))
        .route("/vcs/requests/{id}/wait", get(wait_vcs_request))
        .route("/vcs/requests/{id}/dismiss", post(post_vcs_request_dismiss))
        .route("/vcs/requests/{id}/approve", post(post_vcs_request_approve))
        .route("/vcs/requests/{id}/refuse", post(post_vcs_request_refuse))
        .route("/vcs/requests/{id}/cancel", post(post_vcs_request_cancel))
        // The catalogue `POST /projects/{id}/git-ops` validates against. No project id: the answer is
        // `vcs::GIT_OP_KINDS`, compiled in.
        //
        // In no scope table, for `/github/declarable-ops`' reason: it discloses no project's
        // configuration and the shell holds the control token. Pinned together with that route by
        // `the_declarable_ops_catalogue_is_in_no_scope_table`.
        .route("/vcs/declarable-ops", get(get_declarable_git_ops))
        .route("/worktrees/{run_id}/release", post(post_worktree_release))
        .route("/runs/{id}/judge-verdicts", get(get_judge_opinions_of_run))
}

#[derive(Deserialize)]
pub(super) struct FeedQuery {
    pub(super) project_id: Option<String>,
    pub(super) scope: Option<String>,
    pub(super) q: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) since: Option<String>,
    pub(super) until: Option<String>,
    pub(super) limit: Option<String>,
    /// Only lines whose run or job carries this origin (`voice`); see `feed::SearchFilter::origin`.
    pub(super) origin: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct FeedTimelineQuery {
    /// Required; an `Option` only so a missing one is this handler's 400.
    pub(super) since: Option<String>,
    pub(super) until: Option<String>,
    pub(super) after_id: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct FeedSeenRequest {
    pub(super) through: i64,
}

#[derive(Deserialize)]
pub(super) struct RunsQuery {
    pub(super) project_id: Option<String>,
    pub(super) status: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) q: Option<String>,
    pub(super) since: Option<String>,
    pub(super) until: Option<String>,
    pub(super) limit: Option<String>,
    /// Only the runs still holding a slot (`running` or `awaiting_approval`), which `status` cannot express.
    pub(super) live: Option<bool>,
    /// Only one conversation's turns.
    pub(super) chat_id: Option<String>,
    /// `chat` folds every chat turn into one row per conversation; anything else is a 400.
    pub(super) group: Option<String>,
    /// `hide` leaves conversation turns out; `show`, or absent, keeps them. Anything else is a 400.
    pub(super) chat_turns: Option<String>,
    /// Keyset cursor: the id of the last row already shown; the answer is the page older than it.
    pub(super) before: Option<i64>,
    /// Another machine's runs, from the central's replica; absent, blank or this machine's own id
    /// is the native list.
    pub(super) machine: Option<String>,
}

/// Every operation the shared git queue performs, and whether a project may declare it.
///
/// The git twin of `get_declarable_github_ops`, simpler because no ceiling is narrower than
/// `GIT_OP_KINDS`: every row comes back `declarable: true` and none carries a `half`.
pub(super) async fn get_declarable_git_ops() -> Json<Vec<vcs::DeclarableGitOp>> {
    Json(vcs::declarable_git_ops())
}

/// The search endpoints never return more than this many rows, even when a caller requests more.
pub(super) const SEARCH_LIMIT_MAX: i64 = 200;

pub(super) fn parse_time_bound(
    value: Option<String>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, StatusCode> {
    value
        .map(|value| {
            chrono::DateTime::parse_from_rfc3339(&value)
                .map(|time| time.with_timezone(&chrono::Utc))
                .map_err(|_| StatusCode::BAD_REQUEST)
        })
        .transpose()
}

pub(super) fn parse_search_limit(value: Option<String>) -> Result<i64, StatusCode> {
    match value {
        Some(value) => value
            .parse::<i64>()
            .map(|limit| limit.clamp(1, SEARCH_LIMIT_MAX))
            .map_err(|_| StatusCode::BAD_REQUEST),
        None => Ok(50),
    }
}

/// A feed line plus the origin of its run. Flattened so `FeedEntry`'s keys keep their place.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct FeedLine {
    #[serde(flatten)]
    pub(super) entry: FeedEntry,
    /// The origin of the line's run, or, for a line with no `run_id` whose subject is `job:N`, of
    /// that job. `null` when neither is known or neither recorded one.
    pub(super) origin: Option<String>,
}

/// The job a line with no run is about, from its `job:N` subject.
fn job_of(entry: &FeedEntry) -> Option<i64> {
    match entry.run_id {
        Some(_) => None,
        None => entry.subject.as_deref()?.strip_prefix("job:")?.parse().ok(),
    }
}

const RUN_ORIGINS: &str =
    "SELECT id, origin FROM runs WHERE id IN (SELECT value FROM json_each(?))";
const JOB_ORIGINS: &str =
    "SELECT id, origin FROM jobs WHERE id IN (SELECT value FROM json_each(?))";

/// The recorded origins among `ids`, in one query: `sql` is `RUN_ORIGINS` or `JOB_ORIGINS`
/// (static strings, so nothing dynamic reaches the SQL text).
async fn origins_of(
    pool: &sqlx::SqlitePool,
    sql: &'static str,
    mut ids: Vec<i64>,
) -> sqlx::Result<std::collections::HashMap<i64, String>> {
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let ids = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned());
    let rows = sqlx::query_as::<_, (i64, Option<String>)>(sql)
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, origin)| origin.map(|origin| (id, origin)))
        .collect())
}

/// Wraps `entries` with the origin of their runs (or jobs), one query per table.
pub(super) async fn with_origins(
    pool: &sqlx::SqlitePool,
    entries: Vec<FeedEntry>,
) -> sqlx::Result<Vec<FeedLine>> {
    let runs = origins_of(
        pool,
        RUN_ORIGINS,
        entries.iter().filter_map(|entry| entry.run_id).collect(),
    )
    .await?;
    let jobs = origins_of(
        pool,
        JOB_ORIGINS,
        entries.iter().filter_map(job_of).collect(),
    )
    .await?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            let origin = match (entry.run_id, job_of(&entry)) {
                (Some(run), _) => runs.get(&run).cloned(),
                (None, Some(job)) => jobs.get(&job).cloned(),
                (None, None) => None,
            };
            FeedLine { entry, origin }
        })
        .collect())
}

/// `feed::Timeline` with each line wrapped in its origin; the envelope is unchanged.
#[derive(Debug, serde::Serialize)]
pub(super) struct TimelineLines {
    entries: Vec<FeedLine>,
    truncated: bool,
}

pub(super) async fn get_feed(
    State(state): State<AppState>,
    Query(query): Query<FeedQuery>,
) -> Result<Json<Vec<FeedLine>>, StatusCode> {
    let has_search_filters = query.q.is_some()
        || query.kind.is_some()
        || query.since.is_some()
        || query.until.is_some()
        || query.limit.is_some()
        || query.origin.is_some();
    if !has_search_filters {
        let entries = if query.scope.as_deref() == Some("all") {
            feed::list_all(&state.pool, 50).await
        } else {
            feed::list_feed(&state.pool, query.project_id.as_deref(), 50).await
        };
        let entries = entries.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return with_origins(&state.pool, entries)
            .await
            .map(Json)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }

    let scope = if query.scope.as_deref() == Some("all") {
        feed::FeedScope::All
    } else if let Some(project_id) = query.project_id {
        feed::FeedScope::Project(project_id)
    } else {
        feed::FeedScope::Global
    };
    let entries = feed::search(
        &state.pool,
        &feed::SearchFilter {
            scope,
            q: query.q,
            kind: query.kind,
            since: parse_time_bound(query.since)?,
            until: parse_time_bound(query.until)?,
            limit: parse_search_limit(query.limit)?,
            origin: query.origin,
        },
    )
    .await;
    let entries = entries.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    with_origins(&state.pool, entries)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn get_feed_timeline(
    State(state): State<AppState>,
    Query(query): Query<FeedTimelineQuery>,
) -> Result<Json<TimelineLines>, StatusCode> {
    let since = parse_time_bound(query.since)?.ok_or(StatusCode::BAD_REQUEST)?;
    let until = parse_time_bound(query.until)?;
    feed::timeline_window(since, until, chrono::Utc::now()).map_err(|_| StatusCode::BAD_REQUEST)?;
    let timeline = feed::timeline(
        &state.pool,
        since,
        until,
        query.after_id,
        feed::TIMELINE_MAX,
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let entries = with_origins(&state.pool, timeline.entries)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(TimelineLines {
        entries,
        truncated: timeline.truncated,
    }))
}

pub(super) async fn get_feed_seen(
    State(state): State<AppState>,
) -> Result<Json<feed::Seen>, StatusCode> {
    feed::seen(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn post_feed_seen(
    State(state): State<AppState>,
    Json(body): Json<FeedSeenRequest>,
) -> Result<Json<feed::Seen>, StatusCode> {
    // Refused rather than clamped: no line has a negative id.
    if body.through < 0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    feed::mark_seen(&state.pool, body.through, chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) async fn get_runs(
    State(state): State<AppState>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Vec<runs::RunSearchResult>>, StatusCode> {
    let live = query.live == Some(true);
    // Refused, not ignored: a flat list would be read as conversations.
    let group_by_chat = match query.group.as_deref() {
        None => false,
        Some("chat") => true,
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let hide_chat_turns = match query.chat_turns.as_deref() {
        None | Some("show") => false,
        Some("hide") => true,
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    // A live listing with no explicit limit gets the live ceiling, not search's 50.
    let limit = if live && query.limit.is_none() {
        crate::execution::concurrency::LIVE_LIST_LIMIT
    } else {
        parse_search_limit(query.limit)?
    };
    runs::search_for_machine(
        &state.pool,
        query.machine.as_deref(),
        &runs::SearchFilter {
            project_id: query.project_id,
            status: query.status,
            mode: query.mode,
            q: query.q,
            since: parse_time_bound(query.since)?,
            until: parse_time_bound(query.until)?,
            limit,
            live,
            chat_id: query.chat_id,
            group_by_chat,
            hide_chat_turns,
            before: query.before,
        },
    )
    .await
    .map(Json)
    .map_err(|error| {
        tracing::warn!(?error, "GET /runs: search failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// What a caller may say when asking the VCS queue for something.
///
/// Two fields are deliberately absent, as a security posture:
///
/// - **`project_root`** is resolved by `vcs::resolve_repo` together with the queue's lock key; a
///   caller naming the root could point the daemon's git at any directory it can reach.
/// - **`origin`** comes from the bearer token's scope: it decides whether a human still has to
///   approve, so a caller must not choose it.
#[derive(Deserialize)]
pub(super) struct VcsRequestBody {
    pub(super) project_id: String,
    pub(super) operation: vcs::Op,
}

/// Who the queue records as having asked, derived from the key that authenticated the call.
///
/// `Origin` decides whether a human still has to approve, so this mapping is a security decision:
/// `Human` and `Shell` skip approval; `Run` and `Job` do not.
///
/// `Control` maps to `Human`, and that is where the autonomous path lands too: an orchestrator turn
/// holds the control token and is the only turn given an `--mcp-config`, so its requests arrive as
/// `Control`, not `Run`, carrying the approval of the order that started the turn.
///
/// `ApiToken(Admin)` maps to `Human`, not `Shell` (the desktop app, which already holds the control
/// token): a person minted the key on purpose, so `Human` claims only what is true.
///
/// `Run` cannot reach this route today (a run token opens only the safety gate). `Service`,
/// `TeamRun` and the lesser API levels are refused rather than defaulted: `permits` should already
/// have turned them away, and a default would mean guessing about approval. A department has no
/// `vcs::Origin` because it has no authority to queue a merge.
pub(super) fn vcs_origin(scope: &Scope) -> Result<vcs::Origin, StatusCode> {
    match scope {
        Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin) => Ok(vcs::Origin::Human),
        Scope::Run(id) => Ok(vcs::Origin::Run(*id)),
        Scope::Service(_) | Scope::TeamRun(_) | Scope::Assistant | Scope::ApiToken(_) => {
            Err(StatusCode::FORBIDDEN)
        }
    }
}

/// The body of `POST /vcs/land`.
#[derive(serde::Deserialize)]
pub(super) struct LandBody {
    /// Anywhere inside the asking worktree; resolved to its root.
    pub(super) cwd: String,
    /// The branch this landing is for. `None` means the project's integration branch, which is what
    /// a bare `--land` sends.
    #[serde(default)]
    pub(super) target: Option<String>,
    /// The project owner's override of the task-claims gate. Sent by `nucleos-core --land` only when
    /// `NUCLEOS_ALLOW_CLAIMED_LAND=1` is set in its environment. The daemon cannot tell an agent's
    /// `--land` from a person's (both read the same token), so the guard against an agent using it
    /// is the PreToolUse hook refusing any command that mentions the variable (`ask_daemon.py`).
    #[serde(default)]
    pub(super) override_claimed: bool,
}

/// "I am finished — take this branch." Landing has no git spelling from inside a worktree, so it
/// needs a door of its own.
///
/// Asking is authorisation, not scheduling: the session's completion is the decision, so the row
/// enters `queued` rather than `awaiting_approval`. The queue keeps WHEN: one operation per
/// repository, in order. The merge is computed fresh at execution, so a diverged or conflicting
/// branch aborts before publishing and the row records `failed`.
///
/// The target is `land::integration_branch` unless the caller named one the project admits, and is
/// never read off a worktree's HEAD. This handler only resolves who is asking (cwd to worktree
/// root, branch and repository) and hands the rest to `land.rs`.
///
/// Awaits on both sides of its one write: a disconnect before the insert (git `rev-parse` under
/// `git_exec::OPERATION_TIMEOUT`) writes nothing, and one after leaves a `queued` row that still
/// executes, so `uncancellable` is not needed yet. Whoever adds a second write must use it.
pub(super) async fn land_worktree(
    State(state): State<AppState>,
    Json(body): Json<LandBody>,
) -> Result<Json<vcs::Ticket>, (StatusCode, String)> {
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let refuse = |code: StatusCode, reason: String| (code, reason);

    let root = crate::execution::git_exec::toplevel(std::path::Path::new(&body.cwd), deadline)
        .await
        .map_err(|reason| refuse(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    let source = crate::execution::git_exec::current_branch(&root, deadline)
        .await
        .map_err(|reason| refuse(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    if source.trim() == "HEAD" {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "this worktree is on a detached HEAD, so there is no branch to land".to_owned(),
        ));
    }

    let project_id = crate::execution::vcs::project_for_worktree(&state.pool, &root, deadline)
        .await
        .map_err(|reason| refuse(StatusCode::NOT_FOUND, reason))?;
    let repo = crate::execution::vcs::resolve_repo(&state.pool, &project_id)
        .await
        .map_err(|error| {
            tracing::warn!(project_id, ?error, "land: could not resolve the repository");
            refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{project_id}'s repository could not be resolved"),
            )
        })?;

    let id = crate::execution::land::submit_with(
        &state.pool,
        &repo,
        std::path::Path::new(repo.root()),
        source.trim(),
        body.target.as_deref(),
        deadline,
        crate::execution::vcs::Origin::Shell,
        body.override_claimed,
    )
    .await
    .map_err(|refusal| {
        let code = match &refusal {
            crate::execution::land::LandRefusal::AlreadyOnTarget(_)
            | crate::execution::land::LandRefusal::NothingToLand(_)
            | crate::execution::land::LandRefusal::Claimed(_) => StatusCode::CONFLICT,
            crate::execution::land::LandRefusal::Refused(_) => StatusCode::UNPROCESSABLE_ENTITY,
            crate::execution::land::LandRefusal::NotAdmitted(error) => {
                tracing::warn!(%error, "land: admitting the request failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        refuse(code, refusal.message().to_owned())
    })?;

    vcs_ticket(&state, id, std::time::Duration::ZERO)
        .await
        .map_err(|code| {
            refuse(
                code,
                "the request was admitted but could not be read back".to_owned(),
            )
        })
}

pub(super) async fn submit_vcs_request(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<VcsRequestBody>,
) -> Result<axum::response::Response, axum::response::Response> {
    let origin = vcs_origin(&scope).map_err(IntoResponse::into_response)?;
    let is_discard = matches!(body.operation, vcs::Op::Discard { .. });
    // A push is accepted only with the control or admin token; anything else is refused.
    if matches!(body.operation, vcs::Op::Push { .. })
        && !matches!(
            scope,
            Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin)
        )
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "refusal": "push_root_only",
                "detail": crate::role_policy::PUSH_REFUSAL,
            })),
        )
            .into_response());
    }
    let mut body = body;
    forget_client_worktree(&mut body.operation);
    let pool = state.pool.clone();
    let Json(ticket) = submit_vcs_request_inner(state, origin, body)
        .await
        .map_err(IntoResponse::into_response)?;
    if !is_discard {
        return Ok(Json(ticket).into_response());
    }
    Ok(Json(discard_reply(&pool, ticket).await).into_response())
}

/// A discard is answered with what it did (the snapshot ref to recover from), read from the
/// executor's `output_tail` after waiting as `/vcs/requests/{id}/wait` does.
async fn discard_reply(pool: &sqlx::SqlitePool, ticket: vcs::Ticket) -> serde_json::Value {
    let ticket = vcs::wait_for(pool, ticket.id, vcs::DEFAULT_WAIT)
        .await
        .unwrap_or(ticket);
    let mut reply = serde_json::json!({
        "id": ticket.id,
        "status": ticket.status,
        "ref": null,
        "oid": ticket.result_sha,
        "failure_reason": ticket.failure_reason,
    });
    if ticket.status == "succeeded" {
        let tail: Option<String> =
            sqlx::query_scalar("SELECT output_tail FROM vcs_requests WHERE id = ?")
                .bind(ticket.id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        if let Some(detail) = tail
            .and_then(|tail| serde_json::from_str::<serde_json::Value>(&tail).ok())
            .and_then(|value| value.as_object().cloned())
        {
            for (key, value) in detail {
                reply[key] = value;
            }
        }
    }
    reply
}

/// A rebase's `worktree` is stamped by the session hook (`hooks::session_git`), never by this
/// route. A client-supplied value is a self-claim the executor would trust under the
/// `rebase-own-worktree` grant, so it is dropped and the rebase is judged as asked from nowhere.
fn forget_client_worktree(operation: &mut vcs::Op) {
    if let vcs::Op::Rebase { worktree, .. } = operation {
        *worktree = None;
    }
}

#[cfg(test)]
mod forged_worktree_tests {
    use super::*;

    #[test]
    fn a_client_supplied_rebase_worktree_is_dropped() {
        let body: VcsRequestBody = serde_json::from_value(serde_json::json!({
            "project_id": "p",
            "operation": {
                "op": "rebase", "branch": "feat/x", "onto": "master", "worktree": "C:/somebody-else"
            },
        }))
        .unwrap();
        let mut operation = body.operation;
        assert!(
            matches!(
                &operation,
                vcs::Op::Rebase {
                    worktree: Some(_),
                    ..
                }
            ),
            "the forged field must deserialize, or this test proves nothing: {operation:?}"
        );
        forget_client_worktree(&mut operation);
        assert!(matches!(operation, vcs::Op::Rebase { worktree: None, .. }));
    }
}

async fn submit_vcs_request_inner(
    state: AppState,
    origin: vcs::Origin,
    body: VcsRequestBody,
) -> Result<Json<vcs::Ticket>, StatusCode> {
    let repo = vcs::resolve_repo(&state.pool, &body.project_id)
        .await
        .map_err(|error| match error {
            vcs::ResolveError::UnknownProject => StatusCode::NOT_FOUND,
            // 422: the request was well-formed, but the recorded root is not a repository.
            vcs::ResolveError::NotARepository(reason) => {
                tracing::warn!(project_id = %body.project_id, %reason, "vcs: project root is not a repository");
                StatusCode::UNPROCESSABLE_ENTITY
            }
            vcs::ResolveError::Database(error) => {
                tracing::warn!(%error, "vcs: could not resolve a project");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    let id = vcs::submit(&state.pool, &repo, &body.operation, origin)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "submitting a vcs request failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    // A zero deadline, so submitting and asking later return the same shape.
    vcs_ticket(&state, id, std::time::Duration::ZERO).await
}

pub(super) async fn get_vcs_request(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<vcs::TicketDetail>, StatusCode> {
    let Json(ticket) = vcs_ticket(&state, id, std::time::Duration::ZERO).await?;
    vcs::ticket_detail(&state.pool, id, ticket)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, id, "reading a vcs request's resolution failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
pub(super) struct VcsListQuery {
    pub(super) project_id: Option<String>,
}

pub(super) async fn list_vcs_requests(
    State(state): State<AppState>,
    Query(query): Query<VcsListQuery>,
) -> Result<Json<Vec<vcs::RequestSummary>>, StatusCode> {
    vcs::list(&state.pool, query.project_id.as_deref())
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing vcs requests failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Blocks up to `vcs::DEFAULT_WAIT`, then hands back whatever the ticket says.
///
/// Not wrapped in `uncancellable`: it only reads. `vcs::drain_once` executes git and must never be
/// awaited from a handler, since a disconnect would strand a claimed row and jam the repository.
pub(super) async fn wait_vcs_request(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<vcs::Ticket>, StatusCode> {
    vcs_ticket(&state, id, vcs::DEFAULT_WAIT).await
}

pub(super) async fn vcs_ticket(
    state: &AppState,
    id: i64,
    deadline: std::time::Duration,
) -> Result<Json<vcs::Ticket>, StatusCode> {
    match vcs::wait_for(&state.pool, id, deadline).await {
        Ok(ticket) => Ok(Json(ticket)),
        Err(sqlx::Error::RowNotFound) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, id, "reading a vcs request failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn list_awaiting_approval_runs(
    State(state): State<AppState>,
) -> Result<Json<Vec<AwaitingRun>>, StatusCode> {
    runs::list_awaiting_approval(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RunMessageRequest {
    pub(super) message: String,
}

/// Delivers one mid-run turn to a live run that asked to be steerable.
///
/// Every condition is read from the run's recorded facts, not from `run_messages` holding a sender,
/// so the barrier does not depend on cleanup timing.
///
/// The message is queued, not delivered (202): the run reads it at its next stdin read.
pub(super) async fn post_run_message(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RunMessageRequest>,
) -> Result<StatusCode, StatusCode> {
    let voice = headers
        .get(runs::ORIGIN_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some(crate::assistant_types::Origin::Voice.as_wire());
    if voice {
        tracing::info!(
            run_id = id,
            origin = crate::assistant_types::Origin::Voice.as_wire(),
            "message to a run came from the voice supervisor"
        );
    }
    let run = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT status, mode, steerable FROM runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(run_id = id, %error, "reading a run to steer failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let Some((status, mode, steerable)) = run else {
        return Err(StatusCode::NOT_FOUND);
    };

    // Only a run that opted in has a stdin to reach.
    if steerable == 0 {
        return Err(StatusCode::CONFLICT);
    }
    // A finished run has no process left to tell.
    if status != "running" {
        return Err(StatusCode::CONFLICT);
    }
    // Steering adds a second author to a live session, and a session already holding a stranger's
    // words (email triage) must never gain one. Two checks, since they coincide only while there is
    // one toolless mode.
    if mode == crate::integrations::email::TRIAGE_MODE {
        return Err(StatusCode::FORBIDDEN);
    }
    if runs::tool_policy_for_mode(&mode) == crate::execution::runner::ToolPolicy::None {
        return Err(StatusCode::FORBIDDEN);
    }

    let sender = state.run_messages.lock().unwrap().get(&id).cloned();
    let Some(sender) = sender else {
        return Err(StatusCode::CONFLICT);
    };
    // Raw text, no pictures: `runner.rs` frames the `stream-json` line.
    sender
        .send(crate::execution::runner::LaterTurn {
            text: body.message,
            images: Vec::new(),
            interrupt: false,
            stop_task: None,
        })
        .map_err(|_| StatusCode::CONFLICT)?;
    if voice {
        record_message_origin(
            &state.pool,
            id,
            crate::assistant_types::Origin::Voice.as_wire(),
        )
        .await;
    }
    Ok(StatusCode::ACCEPTED)
}

/// One row in `run_message_origins` (migration 0396) for a message the run accepted. After the send,
/// so a refused message leaves no row. A failed write is logged, not returned: the message is
/// already queued, and a 500 would make the caller send it twice.
pub(super) async fn record_message_origin(pool: &sqlx::SqlitePool, run_id: i64, origin: &str) {
    let written = sqlx::query(
        "INSERT INTO run_message_origins (run_id, origin, created_at) VALUES (?, ?, ?)",
    )
    .bind(run_id)
    .bind(origin)
    .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    .execute(pool)
    .await;
    if let Err(error) = written {
        tracing::warn!(run_id, %error, "recording a message's origin failed");
    }
}

/// Says the turn just sent was the last one: closing the channel gives a steerable run
/// (`--input-format stream-json`) its stdin EOF so it ends normally instead of timing out.
///
/// DELETE and idempotent: 204 for any run that exists, whether or not it was listening, since a
/// closed channel is the requested state and also what a just-finished run looks like.
///
/// No steering barrier, deliberately: it adds nothing to the run's context and ending a
/// conversation is never the unsafe direction.
pub(super) async fn delete_run_message(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    let known = sqlx::query_scalar::<_, i64>("SELECT 1 FROM runs WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(run_id = id, %error, "reading a run to close its turns failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    if known.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    runs::close_steering_channel(&state, id);
    Ok(StatusCode::NO_CONTENT)
}

/// Puts an open git request away without touching its status: 204, 404 for an unknown id, 409 for
/// one that is not open (succeeded, running, or already settled). Admin-only by default-deny, like
/// `/waiting/count` — no scope table entry.
pub(super) async fn post_vcs_request_dismiss(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match vcs::dismiss(&state.pool, id).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(vcs::DismissError::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(vcs::DismissError::NotOpen) => Err(StatusCode::CONFLICT),
        Err(vcs::DismissError::Db(error)) => {
            tracing::warn!(request_id = id, %error, "dismissing a git request failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// The owner approves the test map change a paused merge carries: 204, 404 for an unknown id, 409
/// for a row not waiting for the owner. Admin-only by default-deny, like `/dismiss`.
pub(super) async fn post_vcs_request_approve(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    owner_decision_status(
        id,
        "approving",
        vcs::approve_for_owner(&state.pool, id).await,
    )
}

/// The owner refuses it; the row ends `rejected`. Same answers as approving.
pub(super) async fn post_vcs_request_refuse(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    owner_decision_status(id, "refusing", vcs::refuse_for_owner(&state.pool, id).await)
}

/// The owner cancels a queued request, or a running one whose executor is gone: 204, 404 for an
/// unknown id, 409 for one that cannot be cancelled. Admin-only by default-deny, like `/refuse`.
pub(super) async fn post_vcs_request_cancel(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    owner_decision_status(id, "cancelling", vcs::cancel_request(&state.pool, id).await)
}

pub(super) fn owner_decision_status(
    id: i64,
    verb: &str,
    decided: Result<(), vcs::DismissError>,
) -> Result<StatusCode, StatusCode> {
    match decided {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(vcs::DismissError::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(vcs::DismissError::NotOpen) => Err(StatusCode::CONFLICT),
        Err(vcs::DismissError::Db(error)) => {
            tracing::warn!(request_id = id, %error, "{verb} a paused git request failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn get_run_knowledge(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<crate::brief::RunTrace>, StatusCode> {
    match crate::brief::trace_of(&state.pool, id).await {
        Ok(Some(trace)) => Ok(Json(trace)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(run_id = id, %error, "reading what a run was told failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(super) async fn post_worktree_release(
    State(state): State<AppState>,
    Path(run_id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    // Uncancellable, and the widest window of the three: `git worktree remove` retries on a backoff
    // that can run for half a minute before the run is finally marked `cancelled`.
    match uncancellable(async move { worktree::release(&state.pool, run_id).await }).await? {
        Ok(ReleaseOutcome::Released) => Ok(StatusCode::NO_CONTENT),
        Ok(ReleaseOutcome::NotAwaitingApproval) => Err(StatusCode::CONFLICT),
        Ok(ReleaseOutcome::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(super) async fn get_judge_opinions_of_run(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<crate::judge::JudgeOpinion>>, StatusCode> {
    crate::judge::opinions_for_run(&state.pool, id)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod feed_origin_tests {
    use super::*;
    use crate::auth::Token;
    use crate::execution::runner::FakeCommandRunner;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use std::sync::Arc;
    use tower::ServiceExt;

    const CONTROL: &str = "control-token";

    async fn test_state() -> AppState {
        let pool = crate::testdb::fresh_pool().await;
        AppState {
            startup_config: Default::default(),
            token: Token(CONTROL.to_string()),
            pool,
            channels: Default::default(),
            runner: Arc::new(FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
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
            calendar: std::sync::Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    fn now() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    async fn run_with_origin(state: &AppState, origin: Option<&str>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, mode, origin, created_at)
             VALUES ('p', 'done', 'headless', ?, ?) RETURNING id",
        )
        .bind(origin)
        .bind(now())
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    async fn feed_line(state: &AppState, run_id: Option<i64>, summary: &str) {
        sqlx::query(
            "INSERT INTO feed (project_id, kind, summary, run_id, created_at)
             VALUES (NULL, 'run_finished', ?, ?, ?)",
        )
        .bind(summary)
        .bind(run_id)
        .bind(now())
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn get_json(state: &AppState, uri: &str) -> serde_json::Value {
        let app = routes()
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                crate::auth::require_token,
            ))
            .with_state(state.clone());
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri(uri)
                    .header("Authorization", format!("Bearer {CONTROL}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The line whose `summary` is `summary`, out of a feed array.
    fn line<'a>(rows: &'a serde_json::Value, summary: &str) -> &'a serde_json::Value {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["summary"] == summary)
            .unwrap_or_else(|| panic!("no line {summary:?} in {rows}"))
    }

    fn timeline_uri() -> String {
        let since = (chrono::Utc::now() - chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        format!("/feed/timeline?since={since}")
    }

    #[tokio::test]
    async fn feed_line_of_a_voice_run_carries_origin_voice() {
        let state = test_state().await;
        let run = run_with_origin(&state, Some("voice")).await;
        feed_line(&state, Some(run), "voice-line").await;
        let rows = get_json(&state, "/feed?scope=all").await;
        assert_eq!(line(&rows, "voice-line")["origin"], "voice");
    }

    #[tokio::test]
    async fn feed_line_of_a_run_without_origin_carries_an_explicit_null() {
        let state = test_state().await;
        let run = run_with_origin(&state, None).await;
        feed_line(&state, Some(run), "plain-line").await;
        let rows = get_json(&state, "/feed?scope=all").await;
        let row = line(&rows, "plain-line");
        assert!(
            row.as_object().unwrap().contains_key("origin"),
            "key present: {row}"
        );
        assert!(row["origin"].is_null());
    }

    #[tokio::test]
    async fn feed_line_without_run_id_carries_an_explicit_null() {
        let state = test_state().await;
        feed_line(&state, None, "job-level-line").await;
        let rows = get_json(&state, "/feed?scope=all").await;
        let row = line(&rows, "job-level-line");
        assert!(
            row.as_object().unwrap().contains_key("origin"),
            "key present: {row}"
        );
        assert!(row["origin"].is_null());
    }

    #[tokio::test]
    async fn feed_line_keeps_every_pre_existing_key() {
        let state = test_state().await;
        let run = run_with_origin(&state, Some("voice")).await;
        feed_line(&state, Some(run), "keys-line").await;
        let rows = get_json(&state, "/feed?scope=all").await;
        let row = line(&rows, "keys-line");
        for key in [
            "id",
            "project_id",
            "kind",
            "summary",
            "run_id",
            "subject",
            "created_at",
        ] {
            assert!(
                row.as_object().unwrap().contains_key(key),
                "missing {key}: {row}"
            );
        }
        assert_eq!(row["run_id"], run);
        assert_eq!(row["kind"], "run_finished");
    }

    #[tokio::test]
    async fn timeline_line_of_a_voice_run_carries_origin_voice() {
        let state = test_state().await;
        let run = run_with_origin(&state, Some("voice")).await;
        feed_line(&state, Some(run), "voice-line").await;
        let body = get_json(&state, &timeline_uri()).await;
        assert_eq!(line(&body["entries"], "voice-line")["origin"], "voice");
        assert!(
            body.get("truncated").is_some(),
            "timeline envelope kept: {body}"
        );
    }

    #[tokio::test]
    async fn timeline_lines_without_origin_or_run_id_carry_an_explicit_null() {
        let state = test_state().await;
        let run = run_with_origin(&state, None).await;
        feed_line(&state, Some(run), "plain-line").await;
        feed_line(&state, None, "job-level-line").await;
        let body = get_json(&state, &timeline_uri()).await;
        for summary in ["plain-line", "job-level-line"] {
            let row = line(&body["entries"], summary);
            assert!(
                row.as_object().unwrap().contains_key("origin"),
                "key present: {row}"
            );
            assert!(row["origin"].is_null());
        }
    }

    #[tokio::test]
    async fn with_origins_labels_only_the_voice_run() {
        let state = test_state().await;
        let voice = run_with_origin(&state, Some("voice")).await;
        let plain = run_with_origin(&state, None).await;
        for (run, summary) in [(Some(voice), "a"), (Some(plain), "b"), (None, "c")] {
            feed_line(&state, run, summary).await;
        }
        let entries = feed::list_all(&state.pool, 50).await.unwrap();
        let lines = with_origins(&state.pool, entries).await.unwrap();
        let origin = |summary: &str| {
            lines
                .iter()
                .find(|l| l.entry.summary == summary)
                .unwrap()
                .origin
                .clone()
        };
        assert_eq!(origin("a").as_deref(), Some("voice"));
        assert_eq!(origin("b"), None);
        assert_eq!(origin("c"), None);
    }

    async fn job_with_origin(state: &AppState, origin: Option<&str>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO jobs (project_id, project_root, status, max_items, origin, created_at)
             VALUES ('p', '/r', 'done', 3, ?, ?) RETURNING id",
        )
        .bind(origin)
        .bind(now())
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    async fn job_line(state: &AppState, job: i64, summary: &str) {
        sqlx::query(
            "INSERT INTO feed (project_id, kind, summary, subject, created_at)
             VALUES (NULL, 'job_done', ?, ?, ?)",
        )
        .bind(summary)
        .bind(format!("job:{job}"))
        .bind(now())
        .execute(&state.pool)
        .await
        .unwrap();
    }

    fn summaries(rows: &serde_json::Value) -> Vec<String> {
        let mut found: Vec<String> = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["summary"].as_str().unwrap().to_owned())
            .collect();
        found.sort();
        found
    }

    #[tokio::test]
    async fn a_job_line_carries_the_origin_of_its_job() {
        let state = test_state().await;
        let voice = job_with_origin(&state, Some("voice")).await;
        let plain = job_with_origin(&state, None).await;
        job_line(&state, voice, "voice-job").await;
        job_line(&state, plain, "plain-job").await;
        let rows = get_json(&state, "/feed?scope=all").await;
        assert_eq!(line(&rows, "voice-job")["origin"], "voice");
        assert!(line(&rows, "plain-job")["origin"].is_null());
    }

    #[tokio::test]
    async fn origin_voice_keeps_only_the_voice_runs_and_jobs() {
        let state = test_state().await;
        let voice_run = run_with_origin(&state, Some("voice")).await;
        let plain_run = run_with_origin(&state, None).await;
        let voice_job = job_with_origin(&state, Some("voice")).await;
        let plain_job = job_with_origin(&state, None).await;
        feed_line(&state, Some(voice_run), "voice-run").await;
        feed_line(&state, Some(plain_run), "plain-run").await;
        feed_line(&state, None, "no-run").await;
        job_line(&state, voice_job, "voice-job").await;
        job_line(&state, plain_job, "plain-job").await;

        let rows = get_json(&state, "/feed?scope=all&origin=voice").await;
        assert_eq!(summaries(&rows), vec!["voice-job", "voice-run"]);
        for row in rows.as_array().unwrap() {
            assert_eq!(row["origin"], "voice", "{row}");
        }
        // The filter is applied before the limit, not to the page.
        let one = get_json(&state, "/feed?scope=all&origin=voice&limit=1").await;
        assert_eq!(one.as_array().unwrap().len(), 1);
        // Without it, every line is still there.
        assert_eq!(
            get_json(&state, "/feed?scope=all")
                .await
                .as_array()
                .unwrap()
                .len(),
            5
        );
    }

    async fn message_origins(state: &AppState, run: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT origin FROM run_message_origins WHERE run_id = ? ORDER BY id")
            .bind(run)
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    async fn post_message(state: &AppState, run: i64, origin: Option<&str>) -> StatusCode {
        let app = routes()
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                crate::auth::require_token,
            ))
            .with_state(state.clone());
        let mut request = HttpRequest::builder()
            .method("POST")
            .uri(format!("/runs/{run}/message"))
            .header("Authorization", format!("Bearer {CONTROL}"))
            .header("Content-Type", "application/json");
        if let Some(origin) = origin {
            request = request.header(runs::ORIGIN_HEADER, origin);
        }
        app.oneshot(request.body(Body::from(r#"{"message":"go on"}"#)).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_voice_message_to_a_run_is_recorded_and_others_are_not() {
        let state = test_state().await;
        let run: i64 = sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, mode, steerable, created_at)
             VALUES ('p', 'running', 'headless', 1, ?) RETURNING id",
        )
        .bind(now())
        .fetch_one(&state.pool)
        .await
        .unwrap();
        let (sender, mut receiver) =
            tokio::sync::mpsc::unbounded_channel::<crate::execution::runner::LaterTurn>();
        state.run_messages.lock().unwrap().insert(run, sender);

        assert_eq!(
            post_message(&state, run, Some("voice")).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(post_message(&state, run, None).await, StatusCode::ACCEPTED);
        assert_eq!(
            post_message(&state, run, Some("shell")).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(message_origins(&state, run).await, vec!["voice"]);
        assert_eq!(receiver.recv().await.unwrap().text, "go on");

        // A refused message leaves no row: the channel is gone, so the send fails with 409.
        state.run_messages.lock().unwrap().remove(&run);
        assert_eq!(
            post_message(&state, run, Some("voice")).await,
            StatusCode::CONFLICT
        );
        assert_eq!(message_origins(&state, run).await, vec!["voice"]);
    }
}
