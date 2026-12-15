//! A project's commands, rules and limits (`/projects/{id}/commands*`, `/rules`, `/shell-rules`, `/wip-limit`), and its post-merge colour history (`/postgate/transitions`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/projects/{id}/rules", get(get_project_rules))
        .route("/projects/{id}/wip-limit", post(post_project_wip_limit))
        // The owner's: in no table in `auth.rs`, like `/rules`.
        .route(
            "/projects/{id}/postgate/transitions",
            get(get_project_postgate_transitions),
        )
        .route(
            "/projects/{id}/commands",
            get(get_project_commands).post(post_project_command),
        )
        .route(
            "/projects/{id}/commands/{command_id}",
            delete(delete_project_command),
        )
        .route(
            "/projects/{id}/commands/{command_id}/run",
            post(post_project_command_run),
        )
        // The reach this project declares for itself (shell prefixes, GitHub ops, git ops, land
        // targets; see `project/policy.rs`).
        //
        // **In no table in `auth.rs`, the GETs included, and that absence is the boundary.** The hook
        // reads the shell table per decision with no cache, so one `allow` row binds the very next
        // tool call of every in-flight run. `a_projects_declared_reach_is_in_no_scope_table` pins it.
        //
        // **The DELETEs carry what they delete in the body**: a shell prefix or branch name contains
        // spaces, slashes and dots, so it is not a safe path segment.
        //
        // The emergency stop gates `POST shell-rules` with `allow`, `POST github-ops` and
        // `POST git-ops`, which widen what in-flight runs may do; `declaration_halted` has the
        // argument. A `deny`, `POST land-targets` and all DELETEs stay open with the stop engaged.
        //
        // Refusals are `{"refusal", "detail"}`; a body axum cannot deserialize (malformed JSON,
        // missing or unknown field under `deny_unknown_fields`) is rejected by the extractor as
        // axum's own `text/plain`.
        .route(
            "/projects/{id}/shell-rules",
            get(get_project_shell_rules)
                .post(post_project_shell_rule)
                .delete(delete_project_shell_rule),
        )
}

/// One rule's recorded scheduler state, as the tick writes it. `fires_today` is meaningful only
/// together with `fires_date`.
#[derive(sqlx::FromRow)]
pub(super) struct RuleRunState {
    pub(super) rule_name: String,
    pub(super) last_fired_at: String,
    pub(super) last_head_sha: Option<String>,
    pub(super) fires_date: Option<String>,
    pub(super) fires_today: i64,
    pub(super) command_outcome: Option<String>,
    pub(super) command_exit_code: Option<i64>,
    pub(super) command_output: Option<String>,
    pub(super) command_ended_at: Option<String>,
}

/// What a scheduled `command:` rule did the last time it ran.
#[derive(serde::Serialize)]
pub(super) struct ScheduleCommandView {
    /// `passed`, `failed`, `errored` or `refused`.
    pub(super) outcome: String,
    /// `null` when the command never produced one (refused, timed out, killed).
    pub(super) exit_code: Option<i64>,
    /// The redacted tail of its output, or the reason it was refused.
    pub(super) output: Option<String>,
    pub(super) ended_at: String,
}

/// One scheduled rule, with what the daemon knows about it having run.
#[derive(serde::Serialize)]
pub(super) struct ScheduleView {
    pub(super) name: String,
    pub(super) cron: String,
    /// The one-shot instant, exactly as written in the rules file; empty for a recurring rule.
    pub(super) at: Option<String>,
    /// The program a command rule runs instead of a prompt.
    pub(super) command: Option<String>,
    /// The last result of a command rule; `null` until it has run.
    pub(super) last_command: Option<ScheduleCommandView>,
    pub(super) prompt: String,
    pub(super) cwd: Option<String>,
    pub(super) timezone: Option<String>,
    /// When this fires next, counted from the last time it did — the same anchor the tick uses.
    pub(super) next_fire_at: Option<String>,
    /// Why it will never fire, when that is the answer instead (unparseable cron, unknown
    /// timezone: the tick skips such a rule silently).
    pub(super) problem: Option<String>,
    pub(super) last_fired_at: Option<String>,
    /// How many times it has fired today, against the daemon's own per-rule daily cap.
    pub(super) fires_today: i64,
    pub(super) daily_cap: u32,
}

/// One repo trigger, with the commit it last saw.
#[derive(serde::Serialize)]
pub(super) struct RepoTriggerView {
    pub(super) name: String,
    pub(super) branch: String,
    pub(super) prompt: String,
    /// The SHA recorded the last time this trigger was evaluated. `null` means it is armed and has
    /// not yet seen a first commit to compare against — which fires nothing, by design.
    pub(super) last_sha: Option<String>,
}

/// A project's post-merge gate state as the rules read serves it: read-only, and whole.
#[derive(serde::Serialize)]
pub(super) struct PostgateView {
    pub(super) target: String,
    pub(super) last_green: Option<String>,
    /// The sha a post-merge gate is measuring right now.
    pub(super) running: Option<String>,
    pub(super) red_groups: Vec<String>,
    pub(super) red_since: Option<String>,
    pub(super) red_sha: Option<String>,
    pub(super) red_base: Option<String>,
    /// `flake_check` or `bisect` while a red is being handled, else `null`.
    pub(super) phase: Option<&'static str>,
    pub(super) culprit: Option<String>,
    pub(super) candidates: Vec<String>,
    pub(super) also_suspect: Vec<String>,
    /// The state of the gate's machine this row is in, as the Master diagram lights it.
    pub(super) state: &'static str,
    /// Every bisection probe recorded, in the order it was recorded.
    pub(super) probes: Vec<ProbeView>,
    /// The bisection probe being measured right now.
    pub(super) probe_sha: Option<String>,
    /// The newest tip a daemon verification proved without a full gate.
    pub(super) covered_sha: Option<String>,
    /// `interval` or `busy` while a gate start is held, else `null`.
    pub(super) held: Option<String>,
    pub(super) last_attempted: Option<String>,
    /// The red sha the owner was last told about.
    pub(super) reported_sha: Option<String>,
    /// A revert of the culprit was started.
    pub(super) revert_requested: bool,
    pub(super) revert_sha: Option<String>,
    pub(super) fix_branch: Option<String>,
}

/// One bisection probe: the sha and `green`, `red` or `inconclusive`.
#[derive(serde::Serialize)]
pub(super) struct ProbeView {
    pub(super) sha: String,
    pub(super) verdict: &'static str,
}

impl From<crate::verify::postgate::State> for PostgateView {
    fn from(state: crate::verify::postgate::State) -> Self {
        PostgateView {
            state: state.diagram_state().as_str(),
            probes: state
                .probes
                .into_iter()
                .map(|(sha, probe)| ProbeView {
                    sha,
                    verdict: crate::verify::postgate::probe_text(probe),
                })
                .collect(),
            probe_sha: state.probe_sha,
            covered_sha: state.covered_sha,
            held: state.held_note,
            last_attempted: state.last_attempted_sha,
            reported_sha: state.reported_sha,
            revert_requested: state.revert_merge_sha.is_some(),
            revert_sha: state.revert_sha,
            fix_branch: state.fix_branch,
            target: state.target,
            last_green: state.last_green_sha,
            running: state.running_sha,
            red_groups: state.red_groups,
            red_since: state.red_since_sha,
            red_sha: state.red_sha,
            red_base: state.red_base_sha,
            phase: state.red_phase.map(|phase| phase.as_str()),
            culprit: state.culprit_sha,
            candidates: state.candidates,
            also_suspect: state.also_suspect,
        }
    }
}

/// Everything a project will do without being asked, and everything currently holding it back.
#[derive(serde::Serialize)]
pub(super) struct ProjectRules {
    pub(super) project_id: String,
    pub(super) project_root: Option<String>,
    /// `present`, `absent`, or `unreadable` — the three states the project's `autopilot.yaml` can
    /// be in.
    pub(super) rules_file: &'static str,
    /// Where that file is, as shown to a person: `~/.nucleos/projects/<id>/autopilot.yaml`. Served
    /// because the daemon knows where it reads from.
    pub(super) rules_path: String,
    /// Why the file could not be read, when it could not be (`deny_unknown_fields` makes a typo an
    /// error instead of an empty ruleset).
    pub(super) rules_error: Option<String>,
    pub(super) gate_command: Option<String>,
    /// Whether the VCS queue measures a merge into the target branch before publishing it, which
    /// makes `gate_command` run a second time.
    pub(super) gate_before_publish: bool,
    /// Whether this project's IDE verify switch is on (`POST /projects/{id}/ide-verify`); read-only
    /// here.
    pub(super) ide_verify: bool,
    /// The target branch's post-merge gate state, or `null` while the gate has never recorded one.
    /// Read-only: nothing on this route changes it.
    pub(super) postgate: Option<PostgateView>,
    /// Why the post-merge state could not be read; `postgate` is then null. Absent when it was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) postgate_error: Option<String>,
    /// Who answers an approval a conversation on `auto` would otherwise put to a person.
    pub(super) judge: JudgeView,
    pub(super) schedules: Vec<ScheduleView>,
    pub(super) repo_triggers: Vec<RepoTriggerView>,
    /// The effective open-proposal ceiling: the project's own, else the global default. `null` means
    /// the brake is off.
    pub(super) wip_limit: Option<i64>,
    pub(super) open_review_items: i64,
    /// Pending proposals: what `open_review_items` counts.
    pub(super) open_proposals: i64,
    /// Unreviewed shadow decisions: evidence for review, not WIP, so they never hold the brake.
    pub(super) open_shadow_decisions: i64,
    /// Whether that ceiling is currently refusing new autonomous work.
    pub(super) queue_full: bool,
}

/// What a project does on its own: its stored `autopilot` settings plus the WIP ceiling from the
/// database, which together decide whether autonomous work happens at all.
pub(super) async fn get_project_rules(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProjectRules>, StatusCode> {
    let project_root: Option<String> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .flatten();

    // Read even without a root: an `off` project has no root on record but can still have rules.
    // One snapshot answers all three questions, so they cannot disagree.
    let (rules_file, rules_error, loaded) = {
        let snapshot = crate::settings::global().snapshot();
        match crate::project::rules::read_from::<crate::config::AutopilotRules>(&snapshot, &id) {
            Ok(rules) => {
                let present = snapshot
                    .entry(&crate::settings::Scope::project(&id), "autopilot")
                    .is_some();
                (if present { "present" } else { "absent" }, None, rules)
            }
            Err(error) => (
                "unreadable",
                Some(error.to_string()),
                crate::config::AutopilotRules::default(),
            ),
        }
    };
    let rules_path =
        crate::project::state::display_path(&id, crate::project::state::AUTOPILOT_FILE);

    let state_rows: Vec<RuleRunState> = sqlx::query_as(
        "SELECT rule_name, last_fired_at, last_head_sha, fires_date, fires_today,
                command_outcome, command_exit_code, command_output, command_ended_at
           FROM scheduler_state
          WHERE project_id = ?",
    )
    .bind(&id)
    .fetch_all(&state.pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let now = chrono::Utc::now();
    let today = now.date_naive().to_string();
    // One table holds both kinds of rule, keyed by name.
    let by_rule: std::collections::HashMap<&str, &RuleRunState> = state_rows
        .iter()
        .map(|row| (row.rule_name.as_str(), row))
        .collect();

    let schedules = loaded
        .schedules
        .iter()
        .map(|rule| {
            let recorded = by_rule.get(rule.name.as_str());
            let last_fired_at = recorded.map(|row| row.last_fired_at.clone());
            // Anchored on the last fire as the tick does; counting from now would skip an overdue
            // window.
            let since = last_fired_at
                .as_deref()
                .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                .map(|stamp| stamp.with_timezone(&chrono::Utc))
                .unwrap_or(now);
            // A one-shot already fired (last fire after its instant) shows neither a next fire nor
            // `next_fire`'s "at most once" problem. A last fire equal to the instant is an `at`
            // that was already past when first seen: it never fires, and says so.
            let one_shot_order = last_fired_at
                .as_deref()
                .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
                .and_then(|fired| match crate::execution::scheduler::at_instant(rule) {
                    Some(Ok(at)) => Some((fired.with_timezone(&chrono::Utc), at)),
                    _ => None,
                })
                .map(|(fired, at)| (fired.cmp(&at), at));
            let (next_fire_at, problem) = match one_shot_order {
                Some((std::cmp::Ordering::Greater, _)) => (None, None),
                Some((std::cmp::Ordering::Equal, _)) => (
                    None,
                    Some(format!(
                        "its at ({}) was already in the past when the daemon first saw it; it never fires",
                        rule.at.as_deref().unwrap_or_default()
                    )),
                ),
                _ => match crate::execution::scheduler::next_fire(rule, since) {
                    Ok(next) => (Some(next.to_rfc3339()), None),
                    Err(problem) => (None, Some(problem)),
                },
            };
            // A count carrying another day's date is zero; the daemon resets by comparing dates.
            let fires_today = recorded
                .filter(|row| row.fires_date.as_deref() == Some(today.as_str()))
                .map_or(0, |row| row.fires_today);
            let last_command = recorded.and_then(|row| {
                Some(ScheduleCommandView {
                    outcome: row.command_outcome.clone()?,
                    exit_code: row.command_exit_code,
                    output: row.command_output.clone(),
                    ended_at: row.command_ended_at.clone()?,
                })
            });
            ScheduleView {
                name: rule.name.clone(),
                cron: rule.cron.clone(),
                at: rule.at.clone(),
                command: rule.command.clone(),
                last_command,
                prompt: rule.prompt.clone(),
                cwd: rule.cwd.clone(),
                timezone: rule.timezone.clone(),
                next_fire_at,
                problem,
                last_fired_at,
                fires_today,
                daily_cap: crate::execution::scheduler::DAILY_CAP,
            }
        })
        .collect();

    let repo_triggers = loaded
        .repo_triggers
        .iter()
        .map(|trigger| RepoTriggerView {
            name: trigger.name.clone(),
            branch: trigger.branch.clone(),
            prompt: trigger.prompt.clone(),
            last_sha: by_rule
                .get(trigger.name.as_str())
                .and_then(|row| row.last_head_sha.clone()),
        })
        .collect();

    let wip_limit = crate::wip::wip_limit(&state.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let items = crate::wip::open_review_items(&state.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let open_review_items = items.total();

    let judge: JudgeView = crate::project::policy::judge(&state.pool, &id).await.into();
    let ide_verify = crate::governance::autopilot::ide_verify_enabled(&state.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (postgate, postgate_error) = match crate::verify::postgate::load(&state.pool, &id).await {
        Ok(row) => (row.map(PostgateView::from), None),
        Err(error) => {
            tracing::warn!(
                %error, project_id = %id,
                "rules: cannot read the post-merge state; serving the rules without it"
            );
            (
                None,
                Some("the post-merge state could not be read; see the daemon log".to_owned()),
            )
        }
    };

    Ok(Json(ProjectRules {
        project_id: id,
        project_root,
        rules_file,
        rules_path,
        rules_error,
        gate_command: loaded.gate_command.clone(),
        gate_before_publish: loaded.gate_before_publish,
        ide_verify,
        postgate,
        postgate_error,
        judge,
        schedules,
        repo_triggers,
        wip_limit,
        open_review_items,
        open_proposals: items.proposals,
        open_shadow_decisions: items.shadow_decisions,
        queue_full: crate::wip::queue_full(open_review_items, wip_limit),
    }))
}

const TRANSITIONS_DEFAULT_LIMIT: i64 = 100;
const TRANSITIONS_MAX_LIMIT: i64 = 500;

#[derive(Deserialize)]
pub(super) struct TransitionsQuery {
    pub(super) limit: Option<i64>,
}

/// The project's post-merge colour changes, newest first.
pub(super) async fn get_project_postgate_transitions(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<TransitionsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let limit = query.limit.unwrap_or(TRANSITIONS_DEFAULT_LIMIT);
    if !(1..=TRANSITIONS_MAX_LIMIT).contains(&limit) {
        return Err(refusal(StatusCode::BAD_REQUEST, "limit_out_of_range"));
    }
    project_is_on_the_roster(&state, &id).await?;
    let transitions = crate::verify::postgate::history(&state.pool, &id, limit)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading the post-merge history failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;
    Ok(Json(serde_json::json!({ "transitions": transitions })))
}

#[derive(Deserialize)]
pub(super) struct WipLimitRequest {
    /// `null` switches the brake off for this project.
    pub(super) limit: Option<i64>,
}

/// Sets one project's open-proposal ceiling. A negative ceiling is refused: `queue_is_full`
/// compares `open >= limit`, so it would mean "never start anything again".
pub(super) async fn post_project_wip_limit(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<WipLimitRequest>,
) -> Result<StatusCode, StatusCode> {
    if body.limit.is_some_and(|limit| limit < 0) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let updated = sqlx::query("UPDATE autopilot_state SET wip_limit = ? WHERE project_id = ?")
        .bind(body.limit)
        .bind(&id)
        .execute(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(project_id = %id, %error, "setting a project WIP limit failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    if updated.rows_affected() == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

/* ------------------------------------------------------- project commands -- */

/// Everything this project can be asked to do to itself, overlay applied.
pub(super) async fn get_project_commands(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<crate::project::commands::ProjectCommand>>, StatusCode> {
    crate::project::commands::list(&state.pool, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "listing project commands failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
pub(super) struct DeclareRequest {
    pub(super) name: String,
    pub(super) command: String,
    #[serde(default)]
    pub(super) cwd: Option<String>,
    #[serde(default)]
    pub(super) is_gate: bool,
    /// Absent means 0, which is what almost every command means by passing.
    #[serde(default)]
    pub(super) pass_exit_code: Option<i64>,
    /// Absent means `person` (default-deny: an autonomous run may not execute it).
    #[serde(default)]
    pub(super) runnable_by: Option<crate::project::commands::RunnableBy>,
    /// Roles allowed to run it. Absent means no role restriction.
    #[serde(default)]
    pub(super) roles: Option<Vec<crate::role_policy::Role>>,
    /// Deepest tree level allowed to run it. Absent means no depth limit.
    #[serde(default)]
    pub(super) max_depth: Option<i64>,
}

/// Declares one of this project's own commands, replacing any of the same name.
///
/// No kill-switch check: this only records a command, like `POST /wip-limit`, and starts nothing.
/// The stop belongs on the route that spawns a process (`post_project_command_run`).
pub(super) async fn post_project_command(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DeclareRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let root = resolve_project_root(&state, &id)
        .await
        .map_err(|status| refusal(status, "no_project_root"))?;

    if let Err(invalid) =
        crate::project::commands::validate(&body.name, &body.command, body.cwd.as_deref())
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "refusal": "invalid", "detail": invalid.to_string() })),
        ));
    }

    if body.max_depth.is_some_and(|depth| depth < 0) {
        return Err(refusal_with_detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid",
            "max_depth cannot be negative".to_owned(),
        ));
    }

    // What `validate` cannot check: that the directory exists. Checked again when it runs.
    if let Some(cwd) = body.cwd.as_deref() {
        working_directory(&root, cwd)?;
    }

    let id_for_log = id.clone();
    let new_id = crate::project::commands::declare(
        &state.pool,
        &id,
        crate::project::commands::Declaration {
            name: body.name,
            command: body.command,
            cwd: body.cwd,
            is_gate: body.is_gate,
            pass_exit_code: body.pass_exit_code.unwrap_or(0),
            runnable_by: body
                .runnable_by
                .unwrap_or(crate::project::commands::RunnableBy::Person),
            permission: crate::role_policy::Permission {
                roles: body.roles,
                max_depth: body.max_depth,
            },
        },
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error, project_id = %id_for_log, "declaring a project command failed");
        refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
    })?;

    Ok(Json(serde_json::json!({ "id": new_id })))
}

/// Forgets one of this project's commands.
pub(super) async fn delete_project_command(
    State(state): State<AppState>,
    Path((id, command_id)): Path<(String, i64)>,
) -> Result<StatusCode, StatusCode> {
    match crate::project::commands::remove(&state.pool, &id, command_id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, project_id = %id, "forgetting a project command failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Where a command runs, resolved and refused as one answer.
///
/// A path is refused unless it resolves inside the project and is a directory (the readers' guard),
/// and is re-checked at run time because the declaration was checked earlier.
pub(super) fn working_directory(
    root: &std::path::Path,
    cwd: &str,
) -> Result<PathBuf, (StatusCode, Json<serde_json::Value>)> {
    let resolved =
        inspect::resolved_within(root, cwd).map_err(|error| match inspect_status(error) {
            StatusCode::NOT_FOUND => refusal(StatusCode::UNPROCESSABLE_ENTITY, "cwd_missing"),
            status => refusal(status, "cwd_unsafe"),
        })?;
    if !resolved.is_dir() {
        return Err(refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cwd_not_a_folder",
        ));
    }
    Ok(resolved)
}

/// Runs one of this project's commands and answers before it finishes.
///
/// **202 and not the output**: a suite takes minutes, and the result lands on the command's own row
/// for the page to read back.
///
/// The refusals, in the order they are asked:
///
/// 1. **423, the emergency stop.** First, because it is about the machine, not this request.
/// 2. **404**, no folder, or no such command in this project (the `project_id` in the lookup keeps
///    an id in a URL from naming another project's row).
/// 3. **403**, a command marked `person` reached by an agent's key.
/// 4. **422**, a working directory that has gone or is not a directory.
/// 5. **409**, already running. The claim is a conditional UPDATE, so two clicks cannot both start
///    the suite in one folder.
pub(super) async fn post_project_command_run(
    State(state): State<AppState>,
    Extension(scope): Extension<crate::auth::Scope>,
    Path((id, command_id)): Path<(String, i64)>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    let halted = crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
        || crate::governance::autopilot::scoped_kill_engaged(&state.pool, "project", &id)
            .await
            .unwrap_or(true);
    if halted {
        return Err(refusal(StatusCode::LOCKED, "kill_switch"));
    }

    let root = resolve_project_root(&state, &id)
        .await
        .map_err(|status| refusal(status, "no_project_root"))?;

    let command = crate::project::commands::get(&state.pool, &id, command_id)
        .await
        .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))?
        .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "no_such_command"))?;

    if crate::project::commands::caller_is_an_agent(&scope)
        && command.runnable_by != crate::project::commands::RunnableBy::Agent
    {
        return Err(refusal(StatusCode::FORBIDDEN, "person_only"));
    }

    if command.permission != crate::role_policy::Permission::default() {
        // A run's key resolves through its node; the owner's token has no run.
        let run_id = match &scope {
            crate::auth::Scope::Run(run_id) => Some(*run_id),
            _ => None,
        };
        let who = crate::role_policy::resolve_requester(
            &state.pool,
            &crate::role_policy::Caller {
                agent_id: None,
                agent_type: None,
                subagent: false,
            },
            run_id,
        )
        .await;
        if !command.permission.admits(&who) {
            return Err(refusal_with_detail(
                StatusCode::FORBIDDEN,
                "role_not_permitted",
                format!(
                    "`{}` may be run only by {}",
                    command.name,
                    command.permission.who_may()
                ),
            ));
        }
    }

    let cwd = match command.cwd.as_deref() {
        Some(cwd) => working_directory(&root, cwd)?,
        None => root.clone(),
    };

    let pool = state.pool.clone();
    let project_id = id.clone();
    let name = command.name.clone();
    let text = command.command.clone();
    let pass = command.pass_exit_code;

    // The claim and the spawn run uncancellable (as in `create_run`): a client disconnect between
    // them would leave a row saying `running` with nothing running.
    let claimed = uncancellable(async move {
        // A failed claim is a storage error, not `already_running`.
        match crate::project::commands::mark_running(&pool, &project_id, command_id).await {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => return Err(error),
        }
        tokio::spawn(async move {
            // The reference is the same directory the command runs in, on purpose: this runs in the
            // project's own checkout, so `run_gate`'s tamper check is a no-op by construction.
            // Passing the project root would report a tamper for a subdirectory's scripts.
            //
            // In a task of its own so a panic still reaches `finish`; otherwise the row would say
            // `running` and every later click would be refused as `already_running`.
            let measured = tokio::spawn(async move {
                crate::sandbox::gate::run_gate(
                    crate::sandbox::RunMode::QueueGate,
                    &cwd,
                    &cwd,
                    &text,
                    crate::project::commands::COMMAND_TIMEOUT,
                )
                .await
            })
            .await;
            let finished = match measured {
                Ok(outcome) => crate::project::commands::verdict(pass, outcome),
                Err(error) => {
                    tracing::error!(%error, command_id, "a project command's task ended without a result");
                    crate::project::commands::Finished {
                        outcome: crate::project::commands::Outcome::Errored,
                        exit_code: None,
                        output: Some(format!("the command's task ended without a result: {error}")),
                    }
                }
            };
            let said = match finished.outcome {
                crate::project::commands::Outcome::Passed => format!("{name} passed"),
                crate::project::commands::Outcome::Failed => match finished.exit_code {
                    Some(code) => format!("{name} failed with exit {code}"),
                    None => format!("{name} failed"),
                },
                // Never "failed": a command that could not be measured says nothing about the project.
                _ => format!("{name} could not be measured"),
            };
            if let Err(error) =
                crate::project::commands::finish(&pool, command_id, finished).await
            {
                tracing::error!(%error, command_id, "a project command finished and was not recorded");
            }
            let _ = crate::feed::append(&pool, Some(&project_id), "command_finished", &said, None, None)
                .await;
        });
        Ok(true)
    })
    .await
    .map_err(|status| refusal(status, "internal"))?
    .map_err(|error: sqlx::Error| {
        tracing::warn!(%error, command_id, "claiming a project command failed");
        refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
    })?;

    if !claimed {
        return Err(refusal(StatusCode::CONFLICT, "already_running"));
    }
    Ok(StatusCode::ACCEPTED)
}

/// One declared shell rule, whole.
///
/// A row per rule, so the verdict and note travel with it: what the GET returns is field-for-field
/// what the POST takes. Named `View` to avoid a third `ProjectRules`.
///
/// The prefixes come back folded, as the table stores and enforces them; `tool` says which fold
/// applied (a command is lower-cased, a path is not).
///
/// `created_at` is when the prefix was first declared, not last edited: `declare_shell_rule`'s
/// `DO UPDATE` leaves the column alone.
#[derive(serde::Serialize)]
pub(super) struct ShellRuleView {
    pub(super) prefix: String,
    /// Which tool this rule governs the writes of, or `null` for a rule about a command prefix.
    ///
    /// Serialised on every row, `null` included: `deny migrations` (a command nobody may run) and
    /// `deny Edit migrations` (a directory nothing may write into) differ only by this field. `null`
    /// and never `""`, as in `DeclaredShellRule::tool`: the empty string is SQLite's business,
    /// forced by a UNIQUE index that treats every NULL as distinct.
    pub(super) tool: Option<String>,
    pub(super) verdict: crate::project::policy::Verdict,
    /// `null` for a rule declared with no justification.
    pub(super) note: Option<String>,
    pub(super) created_at: String,
}

/// What this project's worktrees may run without asking, and what they may never run. Write rules
/// and command rules come back in one list, ordered by tool then prefix (`declared_shell_rules`'
/// `ORDER BY`).
pub(super) async fn get_project_shell_rules(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<ShellRuleView>>, StatusCode> {
    crate::project::policy::declared_shell_rules(&state.pool, &id)
        .await
        .map(|rules| {
            Json(
                rules
                    .into_iter()
                    .map(|rule| ShellRuleView {
                        prefix: rule.prefix,
                        tool: rule.tool,
                        verdict: rule.verdict,
                        note: rule.note,
                        created_at: rule.created_at,
                    })
                    .collect(),
            )
        })
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "reading a project's shell rules failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// `deny_unknown_fields` on this and its three siblings: a misspelled field (`"notes"` for `"note"`)
/// would otherwise answer 204 and erase the stored note, since `declare_shell_rule` overwrites it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ShellRuleDeclaration {
    pub(super) prefix: String,
    /// The tool whose writes this rule is about, or absent for a rule about a command prefix.
    ///
    /// Admissible values are checked in the handler, not by a type, so the refusal can name the
    /// offending value (see `unknown_tool`).
    #[serde(default)]
    pub(super) tool: Option<String>,
    pub(super) verdict: crate::project::policy::Verdict,
    /// Why, for whoever reads the list next. Never consulted by the classifier.
    #[serde(default)]
    pub(super) note: Option<String>,
}

/// Declares one shell rule, or changes the verdict of one already declared.
///
/// **Idempotent**: `declare_shell_rule`'s `ON CONFLICT (project_id, tool, prefix) DO UPDATE` makes a
/// second POST of the same rule an edit. `deny migrations` and `deny Edit migrations` are two rules
/// that may both stand. `a_declared_shell_rule_comes_back_folded_and_then_goes` pins the edit.
///
/// **`note = excluded.note` is a plain overwrite, not a `COALESCE`**, so a second POST carrying no
/// `note` writes `NULL` over an existing one. An editor must send the existing note back with the
/// verdict.
///
/// **The shape guard is asked of an `allow` and never of a `deny`.** `classify_segment` requires
/// `shell_form_is_readable(&normalized) && rules.allows(&normalized)`, so an `allow` of an
/// unreadable shape could never fire. `classify_shell_command` consults `rules.denies` at the line
/// level with no shape guard, so denies of `tail -f` or `curl … | sh` are enforced and must be
/// storable.
///
/// **A write rule can only deny.** `classifier::classify` has no allow branch on a write path and
/// `project::policy::shell_rules` drops a tool-carrying `allow`, so one that names a tool is refused
/// with `unenforceable_allow` rather than stored as a permission that decides nothing.
///
/// Refusals name the offending value.
pub(super) async fn post_project_shell_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ShellRuleDeclaration>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    // The stop first, as in `post_project_command_run`; asked only for an `allow`, the only verdict
    // that widens (see `declaration_halted`).
    if body.verdict == crate::project::policy::Verdict::Allow {
        declaration_halted(&state, &id).await?;
    }
    project_is_on_the_roster(&state, &id).await?;

    // Emptiness is two questions. This asks whether anything arrived. Whether a path prefix survives
    // `fold_path_prefix` (`"/"`, `"\\"` and `"///"` fold to empty) is asked in the `Some(tool)` arm
    // below; the command fold (`fold_prefix`) never empties a trimmed string.
    let prefix = body.prefix.trim();
    within_length("prefix", prefix)?;
    if prefix.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "empty_prefix",
                "detail": "a shell rule has to name a prefix",
            })),
        ));
    }

    // Which tool's writes this rule is about, or `None` for a command prefix. Refused by name here
    // so a value the column's `CHECK` would reject never reaches it (that would be an unnamed 500).
    //
    // Asked of `classifier::WRITE_TOOLS`, not a second list. The column's CHECK is necessarily a
    // second copy (SQL cannot read a Rust const); a test sends every name on this list at the table.
    let tool = body.tool.as_deref();
    if let Some(tool) = tool
        && !crate::governance::classifier::WRITE_TOOLS.contains(&tool)
    {
        let governed = crate::governance::classifier::WRITE_TOOLS
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "unknown_tool",
                "detail": format!(
                    "`{tool}` is not a tool whose writes this núcleo governs: only {governed} \
                     reach the write chain in `classifier::classify`, so a rule about anything \
                     else would be stored and never consulted. Send no tool at all for a rule \
                     about a COMMAND prefix."
                ),
            })),
        ));
    }

    // Which shape guard applies depends on the kind of prefix: a path is not a shell line, and
    // `shell_form_is_readable` would refuse ordinary directory names for looking like flags.
    match tool {
        // The shape guard is asked only of an `allow` (see the doc above).
        None => {
            if body.verdict == crate::project::policy::Verdict::Allow
                && !crate::governance::classifier::shell_form_is_readable(prefix)
            {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({
                        "refusal": "unmatchable_prefix",
                        "detail": format!(
                            "`{prefix}` can never be allowed: `classify_segment` guards \
                             `rules.allows` with the same shape check this just failed, so the \
                             permission would be stored and never fire. Declared as a `deny` it \
                             would be enforced."
                        ),
                    })),
                ));
            }
        }
        Some(tool) => {
            // A write rule can only deny (see the doc above).
            if body.verdict == crate::project::policy::Verdict::Allow {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({
                        "refusal": "unenforceable_allow",
                        "detail": format!(
                            "a rule about a tool can only REFUSE. `{tool}` allowed to write to \
                             `{prefix}` would be stored and decide nothing: the write chain in \
                             `classifier::classify` ends at `read-local`, so there is no allow \
                             side for it to reach, and `project::policy::shell_rules` drops such a \
                             row on the way back out of the table. Declared as a `deny` the same \
                             path WOULD be enforced — `{tool}` would be refused at it and at \
                             everything under it."
                        ),
                    })),
                ));
            }
            // The second half of `empty_prefix`: `fold_path_prefix` writes `\` as `/` and strips the
            // trailing `/`, so a prefix of only separators survives the trim above and would hit the
            // column's `prefix <> ''` CHECK as an unnamed 500. Asked by calling the fold
            // (`fold_for`), never by restating it, so the guard cannot drift from what is stored.
            if crate::project::policy::fold_for(Some(tool), prefix).is_empty() {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({
                        "refusal": "empty_prefix",
                        "detail": format!(
                            "`{prefix}` names no path: a path prefix is stored with `\\` written \
                             as `/` and the trailing `/` dropped, so a prefix of nothing but \
                             separators folds to the empty string and there is no rule left to \
                             enforce. Write the path out, relative to the project root — there is \
                             no prefix that means the whole worktree."
                        ),
                    })),
                ));
            }
            // The characters `classifier::lands_inside_the_workspace` refuses in a `cd` target.
            // `normalize_path` glues an unexpanded `~`, `$HOME` or `%USERPROFILE%` onto the
            // workspace, so `~/notes` would deny `<workspace>/~/notes`, which no write can reach. A
            // deny that cannot match is an allow, hence 422.
            if prefix.starts_with('~') || prefix.contains('$') || prefix.contains('%') {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({
                        "refusal": "unmatchable_prefix",
                        "detail": format!(
                            "`{prefix}` can never match a write: a leading `~`, a `$` or a `%` \
                             arrives UNEXPANDED, and `normalize_path` joins it onto the workspace \
                             as an ordinary name — so the refusal would be about a directory that \
                             cannot exist, and a refusal that cannot match is an allow. Write the \
                             path out, relative to the project root."
                        ),
                    })),
                ));
            }
        }
    }

    // A whitespace-only note is no note: stored as `NULL`, so "nobody wrote one" has one spelling.
    let note = body
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());

    // `None` is a shell rule and `Some` a write rule; `declare_shell_rule` picks the fold by it.
    crate::project::policy::declare_shell_rule(&state.pool, &id, tool, prefix, body.verdict, note)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "declaring a project shell rule failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// Which rule to withdraw. A prefix alone does not name a row: the unique index is
/// `(project_id, tool, prefix)`, so `deny migrations` and `deny Edit migrations` are two rules.
/// An absent `tool` means the shell (command prefix) rule.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ShellRuleTarget {
    pub(super) prefix: String,
    /// The tool whose rule to withdraw, or absent for the rule about a command prefix.
    #[serde(default)]
    pub(super) tool: Option<String>,
}

/// Withdraws one shell rule.
///
/// **404 when nothing matched**, taken from the DELETE's `rows_affected` (`forget_shell_rule`), so
/// the prefix is never folded a second time here.
///
/// **No shape guard and no kill switch**: a rule stored before either existed must stay
/// withdrawable, and an emergency stop must never block narrowing a project's autonomy. An unknown
/// tool simply matches no row.
pub(super) async fn delete_project_shell_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ShellRuleTarget>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    project_is_on_the_roster(&state, &id).await?;

    let prefix = body.prefix.trim();
    within_length("prefix", prefix)?;
    if prefix.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "empty_prefix",
                "detail": "a shell rule has to name a prefix",
            })),
        ));
    }

    let tool = body.tool.as_deref();
    let forgotten = crate::project::policy::forget_shell_rule(&state.pool, &id, tool, prefix)
        .await
        .map_err(|error| {
            tracing::warn!(%error, project_id = %id, "forgetting a project shell rule failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        })?;
    if !forgotten {
        // The sentence names the tool too, since two rules can share a prefix. The command half
        // shows the folded spelling via `normalize_command` (which `fold_prefix` wraps); the write
        // half echoes what was sent, because `fold_path_prefix` is private to `project_policy`.
        let detail = match tool {
            None => format!(
                "{id} has declared no rule for `{}`",
                crate::governance::classifier::normalize_command(prefix)
            ),
            Some(tool) => format!("{id} has declared no `{tool}` rule for `{prefix}`"),
        };
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "refusal": "no_such_rule", "detail": detail })),
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// The judge as the window reads it. Tagged because `{"brain": null}` cannot tell "nobody has
/// chosen" from "somebody chose nobody" (the distinction `project::policy::Judge` keeps).
#[derive(serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum JudgeView {
    /// No row. The local brain, on the model it is already configured with.
    Default,
    /// Somebody switched it off. Every question goes to a person.
    Off,
    /// Somebody named one.
    Named {
        brain: String,
        model: Option<String>,
    },
}

impl From<crate::project::policy::Judge> for JudgeView {
    fn from(judge: crate::project::policy::Judge) -> Self {
        match judge {
            crate::project::policy::Judge::Default => Self::Default,
            crate::project::policy::Judge::Off => Self::Off,
            crate::project::policy::Judge::Named { brain, model } => Self::Named {
                brain: brain.as_str().to_owned(),
                model,
            },
        }
    }
}
