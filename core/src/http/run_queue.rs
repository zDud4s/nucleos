//! Runs, the vcs queue, worktrees and the feed (`/runs/*`, `/vcs/*`, `/worktrees`, `/feed`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/feed", get(get_feed))
        // Beside `/feed` and not a parameter on it: `/feed` answers the Telegram sidecar's newest-50
        // listing, and a window of a day oldest-first is a different question with a different
        // shape. Folding it in would put that listing one query-string typo away from a 5000-row
        // answer.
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
        // Beside the run it belongs to. Reads no table: the tail lives in `AppState`, because
        // `run_events` is not written until the run ends and there is nothing durable to read while
        // the thing is actually happening.
        .route("/runs/{id}/tail", get(crate::execution::runs::get_run_tail))
        // Why it stopped, not how it is doing: reads the run row plus, for a `gate` or `timeout`
        // kind only, the `shadow_decisions` leading up to it (spec
        // `<state_dir>/specs/2026-08-29-porque-parou-design.md` §4, §7). Read-only front to back —
        // see `run_stop.rs`.
        .route("/runs/{id}/stop", get(crate::execution::runs::get_run_stop))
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
        // Beside `/vcs/requests` because it admits one, and apart from it because the caller knows
        // something different: a worktree knows where it is standing and nothing else, while
        // `/vcs/requests` is for a caller that already names a project and an operation.
        .route("/vcs/land", post(land_worktree))
        // Two spellings of one read, separated only by how long the caller is willing to hold the
        // line. `/wait` blocks up to `vcs::DEFAULT_WAIT`; the bare route is the same read with a
        // zero deadline, which `wait_for` answers from its first look at the row.
        .route("/vcs/requests/{id}", get(get_vcs_request))
        .route("/vcs/requests/{id}/wait", get(wait_vcs_request))
        .route("/vcs/requests/{id}/dismiss", post(post_vcs_request_dismiss))
        .route("/vcs/requests/{id}/approve", post(post_vcs_request_approve))
        .route("/vcs/requests/{id}/refuse", post(post_vcs_request_refuse))
        .route("/vcs/requests/{id}/cancel", post(post_vcs_request_cancel))
        // The catalogue `POST /projects/{id}/git-ops` validates against, read out loud — the git
        // twin of the route above.
        //
        // **No project id, for the same reason and more completely.** `declarable_github_ops` still
        // intersects two compiled ceilings against a bigger catalogue; `vcs::GIT_OP_KINDS` IS the
        // catalogue, so `vcs::declarable_git_ops` has nothing project-shaped to consult at all — the
        // answer is compiled in, identical for every project on the roster, today and until this
        // binary changes.
        //
        // **In no scope table, for `/github/declarable-ops`' reason:** the response is a function of
        // the binary and discloses no project's configuration, so the grant would buy nobody
        // anything — the caller who needs it is the shell, which already holds the control token,
        // and the three routes it exists to explain are themselves in no table.
        // `the_declarable_ops_catalogue_is_in_no_scope_table` covers both routes together.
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
}

#[derive(Deserialize)]
pub(super) struct FeedTimelineQuery {
    /// Required, and an `Option` only so a missing one is this handler's 400 rather than the
    /// extractor's — the same answer, reached through the one place that explains it.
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
    /// Only the runs still holding a slot. `status` takes one exact value and a slot-holding run is
    /// `running` *or* `awaiting_approval`, so this is not something the existing filter can express.
    ///
    /// Absent, the answer is byte for byte today's — which is what leaves the Runs tab as it is.
    pub(super) live: Option<bool>,
    /// Only one conversation's turns.
    pub(super) chat_id: Option<String>,
    /// `chat` folds every chat turn into one row per conversation; anything else is a 400.
    pub(super) group: Option<String>,
    /// `hide` leaves conversation turns out; `show`, or absent, keeps them. Anything else is a 400.
    pub(super) chat_turns: Option<String>,
    /// Keyset cursor: the id of the last row of the page already shown; the answer is the page
    /// older than it. Absent, the newest page, as before the cursor existed.
    pub(super) before: Option<i64>,
    /// Another machine's runs, from the central's replica; absent, blank or this machine's own id
    /// is the native list.
    pub(super) machine: Option<String>,
}

/// Every operation the shared git queue performs, and whether a project may declare it.
///
/// **The git twin of `get_declarable_github_ops`, and simpler by exactly the gap `vcs::DeclarableGitOp`'s
/// own doc names.** The GitHub catalogue has to serve operations the ceilings refuse, so a caller can
/// draw them as facts rather than as controls; the git queue has no ceiling narrower than
/// `GIT_OP_KINDS` to intersect, so `declarable_git_ops` returns everything it performs and every row
/// comes back `declarable: true`. Nothing here computes a `half` either — every operation in this
/// family is a write the queue performs the same way, never a read in force.
///
/// No project id, for the reason the route comment gives: the answer is compiled into `GIT_OP_KINDS`
/// and is the same for every project on the roster.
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

/// A feed line plus the origin of the run it belongs to (F4 provenance).
///
/// `FeedEntry` lives in nucleos-base and stays untouched; the wrapper flattens it so every
/// pre-existing key keeps its place and `origin` is one more key beside them.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct FeedLine {
    #[serde(flatten)]
    pub(super) entry: FeedEntry,
    /// `null` when the run has no origin, the line has no `run_id`, or the run is unknown.
    pub(super) origin: Option<String>,
}

/// Wraps `entries` with the origin of their runs, from one query over the distinct `run_id`s.
pub(super) async fn with_origins(
    pool: &sqlx::SqlitePool,
    entries: Vec<FeedEntry>,
) -> sqlx::Result<Vec<FeedLine>> {
    let mut run_ids: Vec<i64> = entries.iter().filter_map(|entry| entry.run_id).collect();
    run_ids.sort_unstable();
    run_ids.dedup();
    let mut origins: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    if !run_ids.is_empty() {
        let ids = serde_json::to_string(&run_ids).unwrap_or_else(|_| "[]".to_owned());
        let rows = sqlx::query_as::<_, (i64, Option<String>)>(
            "SELECT id, origin FROM runs WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        origins.extend(
            rows.into_iter()
                .filter_map(|(id, origin)| origin.map(|origin| (id, origin))),
        );
    }
    Ok(entries
        .into_iter()
        .map(|entry| {
            let origin = entry.run_id.and_then(|id| origins.get(&id).cloned());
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
        || query.limit.is_some();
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
    // Refused rather than clamped to zero: no line has a negative id, so a caller sending one has
    // mixed something up, and storing the nearest legal value would hide that from it.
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
    // One grouping exists. Anything else is refused, not ignored: a caller that asked for a
    // grouping and got the flat list would read turns as conversations.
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
    // A live listing with no explicit limit inherits the ceiling of live listings, not search's 50.
    // Without this the daemon would promise a shared constant and hand back the search window — and
    // the client would be the only thing guaranteeing the number, which is no guarantee at all.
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
/// Two fields the queue needs are deliberately NOT here, and their absence is the security posture:
///
/// - **`project_root`** is resolved by `vcs::resolve_repo`, together with the key the queue locks
///   on, and the two can no longer be set apart from each other. A caller that could name the
///   repository root could point the daemon's git at any directory the daemon can reach, which is
///   the same reason `inspect.rs` "never resolves a root itself".
/// - **`origin`** comes from the bearer token's scope. `hooks.rs` states the rule this follows: a
///   value in the body is a claim the caller makes about itself, and here that claim decides whether
///   a human still has to approve the operation — precisely the thing a caller must not choose.
#[derive(Deserialize)]
pub(super) struct VcsRequestBody {
    pub(super) project_id: String,
    pub(super) operation: vcs::Op,
}

/// Who the queue records as having asked, derived from the key that authenticated the call.
///
/// **`Origin` decides whether a human still has to approve**, so the mapping is a security decision,
/// not bookkeeping. `Human` and `Shell` skip approval; `Run` and `Job` do not.
///
/// `Control` → `Human` is the load-bearing arm, and it is also where the *autonomous* path lands —
/// which is not obvious. An orchestrator turn is handed the control token (`assistant.rs`), and only
/// orchestrator turns are given an `--mcp-config`, so when the MCP door opens its requests arrive as
/// `Control`, not as `Run`. That is spec decision 6 working as intended: a turn acting on an order
/// you just gave carries your approval. It is worth stating plainly because the `Run` arm below
/// looks like the one that handles agents, and it is not.
///
/// `ApiToken(Admin)` → `Human`, deliberately, and **not** `Shell`. In this repo "shell" means the
/// Tauri desktop app — which holds the *control* token and therefore already maps to `Human` — so
/// recording `shell` for a durable API key would put a word in the listing that names the one client
/// that did not make the call. `Human` claims only what is true: a person minted this key on purpose
/// and it carries their approval. Whether an unattended admin key *should* pre-approve a merge is a
/// real question, and it belongs with the chunk that defines durable-key provenance rather than
/// being settled by a name chosen here.
///
/// `Run` cannot reach this route today — a run token opens exactly one route, the safety gate — but
/// mapping it costs nothing and is what the MCP tools will need once a run can submit directly.
/// `Service`, `TeamRun` and the lesser API levels are refused rather than guessed at: `permits`
/// should already have turned them away, so a scope arriving here unaccounted for is a routing bug,
/// and defaulting it would mean guessing about approval.
///
/// `TeamRun` is the sharpest of the three. A department has no `vcs::Origin` because it is not
/// allowed to want one: queueing a merge is the act that makes work survive on a branch other
/// people build on, and the teams design gives a department no authority to act at all. When that
/// authority arrives it arrives as its own spec, with a value here chosen on purpose — which is
/// exactly what a default would have taken away.
pub(super) fn vcs_origin(scope: &Scope) -> Result<vcs::Origin, StatusCode> {
    match scope {
        Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin) => Ok(vcs::Origin::Human),
        Scope::Run(id) => Ok(vcs::Origin::Run(*id)),
        Scope::Service(_) | Scope::TeamRun(_) | Scope::Assistant | Scope::ApiToken(_) => {
            Err(StatusCode::FORBIDDEN)
        }
    }
}

/// The one handler here that writes, and therefore the one that owes the cancellation question an
/// answer.
///
/// It awaits on both sides of its one write, and the two sides fail differently. **Before** the
/// insert it awaits git: `resolve_repo` runs a `rev-parse` under `git_exec::OPERATION_TIMEOUT`
/// (300s), and a disconnect during it leaves nothing written at all — the safest of the outcomes
/// here, and worth knowing for the other reason, that a pathological repository can hold this
/// handler for five minutes rather than the moment an INSERT takes. **After** the insert it awaits
/// the read that builds the ticket, so a client disconnecting there drops the future with the row
/// already committed. That half is benign **today** and only today: what is left behind is a
/// `queued` row that will still execute, appears in the listing, and holds no repository — the
/// caller loses its reply, not its request. So `http::uncancellable` is not needed yet.
///
/// It stops being benign the moment submitting becomes two writes — the row plus an approval
/// proposal, which is what the approval chunk adds. A disconnect between them would leave a request
/// that can never be approved. Whoever writes that second write moves this through `uncancellable`
/// at the same time.
#[derive(serde::Deserialize)]
pub(super) struct LandBody {
    /// Anywhere inside the worktree that is asking. Resolved to its root, so a session standing
    /// in a subdirectory asks the same question as one standing at the top.
    pub(super) cwd: String,
    /// The branch this landing is for, when the caller named one. `None` — every caller until
    /// 2026-09-03 — means the project's integration branch, and that has to keep being what an
    /// absent field means: `--land` alone is the spelling almost every session uses.
    #[serde(default)]
    pub(super) target: Option<String>,
    /// The project owner's override of the task-claims gate. Sent by `nucleos-core --land` only when
    /// `NUCLEOS_ALLOW_CLAIMED_LAND=1` is set in its environment. The daemon cannot tell an agent's
    /// `--land` from a person's (both read the same token), so the guard against an agent using it
    /// is the PreToolUse hook refusing any command that mentions the variable (`ask_daemon.py`).
    #[serde(default)]
    pub(super) override_claimed: bool,
}

/// "I am finished — take this branch." The one request a worktree could not previously express.
///
/// **A session can only ever have asked for merges INTO its own branch**, because
/// `merge_from_command` takes the target from the worktree it is standing in and there is no other
/// branch it could name. The reverse — landing the work — has no git spelling from inside the
/// worktree at all: you would have to check out the integration branch, which is the isolation
/// violation a worktree session must not commit, and which its harness blocks outright. So this is
/// not a command to be intercepted; it is a request, and it needed a door of its own.
///
/// **Asking is authorisation; it is not scheduling.** The session's own completion is the decision
/// that the work is ready — a person commanding it, or the agent when it has finished — so the row
/// enters `queued` rather than `awaiting_approval`, and no second approval is invented for a
/// judgement that has already been made. What stays with the queue is WHEN, which is the part a
/// session cannot know: one operation per repository, in order, against a repository that may have
/// moved since the asking.
///
/// **Re-evaluation is not added here because it is already how the queue works.** The merge is
/// computed fresh in the integration worktree at the moment of execution, not at the moment of
/// asking, so a branch that has diverged or a merge that has come to conflict aborts before
/// publishing and the row records `failed` with git's own output. A request that can no longer land
/// says so and stops, which is the behaviour wanted rather than a new mechanism.
///
/// The target is `land::integration_branch` — declared once per project — unless the caller named
/// one this project admits, and in neither case is it read off any worktree's HEAD, which is the
/// defect `land.rs` exists to prevent. This handler no longer decides that, or anything else about
/// what the landing means: it resolves *who is asking* (a `cwd`, turned into a worktree root, a
/// branch and a repository) and hands the rest to `land.rs`. Design decision #8 — the ~60 lines
/// this used to carry moved to the module that now owns them.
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
    // A push is accepted only from the owner's top-level session: the owner's control / admin
    // token. A run (or anything else that reaches this route) is refused with who may.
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

/// A discard is answered with what it did, not just a ticket: the caller needs the snapshot ref to
/// recover from. Waits like `/vcs/requests/{id}/wait`, then reads the result the executor left in
/// `output_tail`. Read-only, so a client that disconnects while waiting costs nothing.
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

/// A rebase's `worktree` is the requester's own checkout, stamped by the session hook
/// (`hooks::session_git`), which submits through `vcs::submit` and never through this route. A value
/// arriving here is a claim the caller makes about itself, and the executor trusts that field to
/// rewrite a checked-out branch under the `rebase-own-worktree` grant — so it is dropped, and the
/// rebase is judged as if asked from nowhere in particular (blocked while a worktree holds it).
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
            // The caller named a project that exists; what is wrong is the root this daemon has
            // recorded for it. 422 rather than 400 or 500: the request was well-formed and the
            // daemon is working, but the state it would act on is not a repository.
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
    // Answered with a zero deadline rather than a bare id: the caller gets the same shape back from
    // submitting as from asking later, so nothing has to special-case the first reply.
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
/// Deliberately NOT wrapped in `uncancellable`: this handler only ever reads, so a client that
/// disconnects mid-wait costs a dropped `SELECT` loop and nothing else. The rule it must keep
/// obeying is the other one — `vcs::drain_once` executes git and must never be awaited from a
/// handler, because a disconnect there would strand a claimed row and jam the repository.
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
/// Every condition is read from the run's own recorded facts, never from `run_messages` holding a
/// sender for it. A channel there says a process is listening; it does not say this run was ever
/// meant to be spoken to, and treating the two as the same thing would make the barrier below
/// depend on cleanup timing rather than on a decision anyone made.
///
/// The message is queued, not delivered: the run reads it when it next reads stdin, which is why this
/// answers 202 rather than 200. What is guaranteed by the time it returns is that the text reached
/// the run's own channel and nothing else's.
pub(super) async fn post_run_message(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RunMessageRequest>,
) -> Result<StatusCode, StatusCode> {
    // There is no per-message column: the run keeps the origin it was created with. A voice
    // message is only logged, so the spoken instruction can be told apart in the daemon log.
    if headers
        .get(runs::ORIGIN_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some(crate::assistant_types::Origin::Voice.as_wire())
    {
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

    // Opting in is what gives the CLI a stdin at all. A run without it has no channel to reach, so
    // the answer is no rather than text buffered for a process that will never read it.
    if steerable == 0 {
        return Err(StatusCode::CONFLICT);
    }
    // A finished run has no process left to tell. Accepting anyway would record an instruction
    // against a transcript that ended before it arrived, which reads afterwards as something the run
    // was told and ignored.
    if status != "running" {
        return Err(StatusCode::CONFLICT);
    }
    // Spec §5.5 from the other side. The pillar's premise is that text a stranger wrote never meets a
    // tool; steering adds a second author to a live session, and the one session that must never gain
    // an author is the one already holding a stranger's words. Kept as two questions — where the run
    // came from, and what it may touch — because they coincide only while there is one toolless mode.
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
    // Raw text, and no pictures: framing a turn as a `stream-json` line is `runner.rs`'s job,
    // because knowing the CLI's wire format is what that module is for, and a second copy of that
    // shape here would drift the day the format does. This route takes a message and nothing else —
    // the door that carries pictures is a conversation's, not a run's.
    sender
        .send(crate::execution::runner::LaterTurn {
            text: body.message,
            images: Vec::new(),
            interrupt: false,
            stop_task: None,
        })
        .map_err(|_| StatusCode::CONFLICT)?;
    Ok(StatusCode::ACCEPTED)
}

/// Says that the turn just sent was the last one, and is what lets a steerable run end at all.
///
/// A run launched with `--input-format stream-json` reads turns until stdin closes, and the daemon
/// holds that stdin open for as long as it holds the run's sender. Without a way to let go of it,
/// such a run could only stop by going silent long enough to trip its progress deadline — and be
/// recorded `timed_out`, a failure status, for having been left listening. Closing the channel gives
/// the CLI its EOF, so the turn ends the way an ordinary run's does and the run is recorded on what
/// it actually did.
///
/// DELETE, and idempotent with it: a channel that is already closed is the state the caller asked
/// for, not a conflict. It answers 204 for any run that exists, whether or not that run was ever
/// listening, because "no such channel" is also what a run that finished a moment ago looks like —
/// and a caller that had to tell those two apart would be handling a race instead of ending a
/// conversation.
///
/// No steering barrier here, deliberately, and it does not narrow the one on `post_run_message`.
/// That barrier exists because steering ADDS an author to a live session; this takes nothing from
/// the caller and puts nothing in the run's context. The only thing it can do is end a conversation,
/// and there is no run for which ending one is the unsafe direction.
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

/// The owner approves the test map change a paused merge carries (spec 2026-10-05 §3.4): 204,
/// 404 for an unknown id, 409 for a row that is not waiting for the owner. Admin-only by
/// default-deny, like `/dismiss`.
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
}
