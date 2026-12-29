//! Resuming a run: an approved resume, a correction, a verdict, and continuing a paused run.

use super::*;

mod verify;
pub use verify::*;

/// The operation this approval should hand to the queue instead of handing back to the run, if it
/// is one at all. **Every `None` here means "keep the behaviour this approval has always had"** — a
/// single-use grant, and the run performs the action itself: never refuse, never queue a guess.
/// Queued only when the tool is a shell, the input parses, the command is one `vcs.rs` can
/// execute, the worktree is on a branch and the project resolves to a repository. Runs git, so call
/// it before the transaction opens.
pub(super) async fn queueable_operation(
    state: &AppState,
    proposal: &crate::proposals::Proposal,
    project_id: &str,
    worktree_path: &str,
) -> Option<(
    crate::execution::vcs::ResolvedRepo,
    crate::execution::vcs::Op,
)> {
    if !matches!(proposal.tool_name.as_deref(), Some("Bash" | "PowerShell")) {
        return None;
    }
    let input: serde_json::Value = serde_json::from_str(proposal.tool_input.as_deref()?).ok()?;
    let command = input.get("command")?.as_str()?;

    // One deadline for both calls, so a slow repository cannot spend the budget twice over.
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    // Read for BOTH parsers, and for different jobs in each: a merge's target is the branch the
    // worktree stands on, while a push only falls back to it when the command did not name one.
    let branch = crate::execution::git_exec::current_branch(std::path::Path::new(worktree_path), deadline)
        .await
        .map_err(|error| {
            tracing::info!(
                worktree = %worktree_path,
                %error,
                "approval: could not read the worktree's branch — authorizing the run instead of queueing"
            );
        })
        .ok()?;
    let op = crate::execution::vcs::merge_from_command(command, &branch)
        .or_else(|| crate::execution::vcs::push_from_command(command, &branch))
        .or_else(|| crate::execution::vcs::tag_from_command(command, &branch))
        // The two that need no worktree branch, so they take none. A fetch names its remote and a
        // deletion names its branch; neither has a half the command line leaves out.
        .or_else(|| crate::execution::vcs::fetch_from_command(command))
        .or_else(|| crate::execution::vcs::branch_delete_from_command(command))
        .or_else(|| crate::execution::vcs::branch_discard_from_command(command))
        .or_else(|| crate::execution::vcs::worktree_discard_from_command(command))
        .or_else(|| crate::execution::vcs::rebase_from_command(command, &branch))?;
    crate::execution::vcs::resolve_repo(&state.pool, project_id)
        .await
        .map_err(|error| {
            // `?` rather than `%`: `ResolveError` is a two-arm enum carrying a source, and it has
            // no `Display` on purpose — the HTTP layer answers its arms with different statuses
            // instead of rendering them.
            tracing::info!(
                project_id,
                ?error,
                "approval: could not resolve the project's repository — authorizing the run instead of queueing"
            );
        })
        .ok()
        .map(|repo| (repo, op))
}

/// How much of the approved action's own text the resume prompt repeats back. A run pays for every
/// token of its own prompt, and a command a loop built can be megabytes.
pub(super) const RESUME_ACTION_CHARS: usize = 600;

/// PURE: the instruction a resumed run is given for the action a human just approved. The resumed
/// agent has no record of attempting anything: the pause happens BEFORE the call runs, so the call
/// never becomes a step in the transcript the resume restores.
pub(super) fn resume_instruction(
    proposal_id: i64,
    tool_name: &str,
    tool_input: Option<&str>,
) -> String {
    // `command` first because it is the field a person would quote; the whole object otherwise, so
    // a tool that is not Bash still shows what it was going to do.
    let action = tool_input
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|value| {
            value
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| value.as_object().map(|_| value.to_string()))
        })
        .map(|text| {
            if text.chars().count() <= RESUME_ACTION_CHARS {
                text
            } else {
                // By chars, not bytes: this is a prompt, and a slice through a UTF-8 boundary
                // panics on exactly the inputs nobody tests with.
                let mut cut: String = text.chars().take(RESUME_ACTION_CHARS).collect();
                cut.push('…');
                cut
            }
        });

    // The note says where it comes from and what it does not authorize: an autonomous agent treats
    // an unexplained instruction appearing mid-conversation as an injection and refuses it.
    let framing = format!(
        "This note comes from the daemon that launched this session, not from anything inside \
         your conversation -- no file, tool result or page you read put it here.\n\n\
         The {tool_name} call is absent from your transcript because the guard runs BEFORE a call \
         does: the attempt is real, the call never happened, and this session is a fresh one \
         continuing that work.\n\n\
         It authorizes that ONE action and nothing else, and it does not relax any rule your task \
         gave you. If carrying it out would break one of those rules, your task wins -- find \
         another way to the same end. Do it only if it is still the right next step, then carry on."
    );

    match action {
        Some(action) => format!(
            "This run paused when it attempted the action below, and that pause has been \
             lifted (proposal #{proposal_id}):\n\n    {action}\n\n{framing}"
        ),
        None => format!(
            "This run paused when it attempted a {tool_name} action, and that pause has been \
             lifted (proposal #{proposal_id}). The action's input could not be read back, so it is \
             not quoted here.\n\n{framing}"
        ),
    }
}

/// Where to resume a paused run that owns no worktree, read from what the run recorded about
/// itself.
pub(super) async fn recorded_tree_of(
    state: &AppState,
    run_id: i64,
) -> Result<(String, String, String), ResumeError> {
    let recorded: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT project_id, cwd FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await?;

    let (Some(project_id), Some(cwd)) = recorded.unwrap_or((None, None)) else {
        return Err(ResumeError::NotResumable(
            "the paused run owns no worktree and recorded no directory to resume in",
        ));
    };

    let project_root = crate::inspect::project_root(&state.pool, &project_id)
        .await?
        .ok_or(ResumeError::NotResumable(
            "the paused run's project has no recorded root to resume against",
        ))?;

    Ok((project_id, project_root, cwd))
}

/// Which of the two wrappers around `continue_paused_run` is running. One core, so a step added for
/// the approval reaches the decline without anybody remembering to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Continuation {
    /// The action may happen: a grant for its class, or its declared git operation queued.
    Approve,
    /// Only the action is refused: no grant, nothing queued, the decline mark written.
    Decline,
}

/// The launch brake for a run continued from `origin_run_id`: the engine is the one that run used,
/// so a codex continuation is never gated. `Err` carries the "try later" text.
pub(super) async fn gate_resume(pool: &sqlx::SqlitePool, origin_run_id: i64) -> Result<(), String> {
    super::limit_brake::gate(
        pool,
        chrono::Utc::now(),
        &engine_of(pool, origin_run_id).await,
        crate::accounts::settings::current().max_claude_runs_per_hour,
    )
    .await
}

/// The engine `run_id` ran on; claude when unrecorded or unreadable.
async fn engine_of(pool: &sqlx::SqlitePool, run_id: i64) -> String {
    sqlx::query_scalar("SELECT COALESCE(runner, 'claude') FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .unwrap_or(None)
        .unwrap_or_else(|| "claude".to_owned())
}

pub async fn resume_approved_run(state: &AppState, proposal_id: i64) -> Result<i64, ResumeError> {
    continue_paused_run(state, proposal_id, Continuation::Approve).await
}

/// Everything a resume does — supersede the paused run, hand over the tree, the slot and the
/// conflict, continue the SAME session with the task under `RESUMED_TASK_HEADER` — except the two
/// things that would let the refused action happen: it writes no `action_grants` row and sends
/// nothing to `vcs::submit_on`.
pub async fn decline_action(state: &AppState, proposal_id: i64) -> Result<i64, ResumeError> {
    continue_paused_run(state, proposal_id, Continuation::Decline).await
}

/// Why a correction did not happen.
#[derive(Debug)]
pub enum CorrectionRefusal {
    AlreadyCorrected,
    HandedOff,
    Trace(String),
    DailyCeiling,
    NoSession,
    NoWorktree,
    NoSlot(String),
    OriginGone,
    NoTask(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CorrectionRefusal {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl CorrectionRefusal {
    pub fn reason(&self) -> String {
        match self {
            Self::AlreadyCorrected => {
                "this task was already corrected once, and a lineage is corrected at most once"
                    .to_owned()
            }
            Self::HandedOff => {
                "the run handed off to a successor, which is working in its tree".to_owned()
            }
            Self::Trace(trace) => trace.clone(),
            Self::DailyCeiling => format!(
                "the project reached {} corrections in the last day",
                crate::judge::resolve::CORRECTIONS_PER_PROJECT_PER_DAY
            ),
            Self::NoSession => "the run recorded no session to continue".to_owned(),
            Self::NoWorktree => "the run's tree is gone".to_owned(),
            Self::NoSlot(why) => format!("no slot to run it in: {why}"),
            Self::OriginGone => "the run's row is gone".to_owned(),
            Self::NoTask(why) => {
                format!("the task this lineage started with could not be read: {why}")
            }
            Self::Db(error) => format!("the correction could not be written: {error}"),
        }
    }
}

pub(super) fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|database_error| database_error.is_unique_violation())
}

/// Continues a gate-failed worktree run's session once, with the gate's output as the correction.
/// Its own function, not `resume_approved_run`: that one skips the kill switch and the budget and
/// needs a pending proposal, and mixing two such sets of safety rules is how one of them gets lost.
/// Refused (`CorrectionRefusal`) when the lineage was already corrected, the run was handed off, or
/// there is no session, worktree or task to continue.
pub async fn resume_for_correction(
    state: &AppState,
    origin: i64,
    exit_code: i32,
) -> Result<i64, CorrectionRefusal> {
    // project_id, session_id, gate_output, lineage root, steerable.
    type OriginRow = (Option<String>, Option<String>, Option<String>, i64, i64);
    let row: Option<OriginRow> = sqlx::query_as(
        "SELECT project_id, session_id, gate_output, COALESCE(lineage_root_id, id), steerable
         FROM runs WHERE id = ?",
    )
    .bind(origin)
    .fetch_optional(&state.pool)
    .await?;
    let Some((project_id, session_id, gate_output, root, steerable)) = row else {
        return Err(CorrectionRefusal::OriginGone);
    };
    // The UNIQUE inside the transaction is still what decides a race.
    let corrected: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM judge_corrections WHERE root_run_id = ?)")
            .bind(root)
            .fetch_one(&state.pool)
            .await?;
    if corrected {
        return Err(CorrectionRefusal::AlreadyCorrected);
    }
    let project_id = project_id.ok_or(CorrectionRefusal::OriginGone)?;
    let session_id = session_id.ok_or(CorrectionRefusal::NoSession)?;
    let (project_root, wt_path, branch): (String, String, String) = sqlx::query_as(
        "SELECT project_root, path, branch FROM worktrees
         WHERE owner_kind = 'run' AND owner_id = ? AND removed_at IS NULL",
    )
    .bind(origin)
    .fetch_optional(&state.pool)
    .await?
    .ok_or(CorrectionRefusal::NoWorktree)?;
    // Outside the transaction, for `resume_approved_run`'s reason: `original_task` walks the runs
    // table with its own connection, and doing that under the write lock is a deadlock.
    let task = original_task(&state.pool, origin)
        .await
        .map_err(|error| CorrectionRefusal::NoTask(error.to_string()))?;
    if task.trim().is_empty() {
        return Err(CorrectionRefusal::NoTask("it is empty".to_owned()));
    }
    if let Err(why) = gate_resume(&state.pool, origin).await {
        return Err(CorrectionRefusal::NoSlot(why));
    }
    let prompt = correction_prompt(exit_code, gate_output.as_deref().unwrap_or_default(), &task);
    let prompt_for_route = prompt.clone();
    let draft = CorrectionDraft {
        origin,
        root,
        project_id: &project_id,
        wt_path: &wt_path,
        branch: &branch,
        prompt: &prompt,
        now: chrono::Utc::now(),
    };
    let correction = write_correction(&state.pool, &draft).await?;

    let daemon_token = mint_run_token(&state.pool, correction).await;
    let rules = crate::project::rules::autopilot(&project_id);
    // A correction is the same work continuing, so it runs under the ceiling the project names.
    let max_turns = rules.as_ref().ok().and_then(|rules| rules.max_turns);
    let gate_config = GateConfig::of_project(&project_id, &project_root);
    let governed_by_classifier = classifier_governs_tools(
        "worktree",
        crate::execution::runner::ToolPolicy::Unrestricted,
        Some(std::path::Path::new(&wt_path)),
    );
    let mut child_env = run_env(
        &daemon_token,
        correction,
        None,
        crate::speed::Capacity::solo(),
        // A correction runs in a worktree of its own, outside any tree.
        false,
    );
    crate::resources::caches::apply_project_opt_out(
        &mut child_env,
        std::path::Path::new(&project_root),
    );
    // A correction continues the failed run's session, so it is routed as a resume: only the
    // runner that holds the session is eligible and the advice is recorded, never applied.
    let route = Some(crate::models::route_advice::RouteQuery {
        task: prompt_for_route,
        stage: None,
        item: None,
        resume: true,
        restrict_runners: None,
        pin: None,
        judged_later: false,
        effort: None,
        codex_profile: None,
    });
    let model = crate::models::route_advice::launch_model(
        &state.pool,
        correction,
        state.runner.as_ref(),
        route.as_ref(),
    )
    .await;
    spawn_run(
        state,
        state.runner.clone(),
        correction,
        prompt,
        Some(project_id),
        Some(std::path::PathBuf::from(&wt_path)),
        if governed_by_classifier {
            crate::execution::runner::Permission::Bypass
        } else {
            crate::execution::runner::Permission::Default
        },
        Some(session_id.clone()),
        session_id,
        false,
        Some((
            "worktree_run_completed".to_owned(),
            format!("correction run completed on {branch}"),
        )),
        gate_config,
        1,
        crate::execution::runner::ToolPolicy::Unrestricted,
        child_env,
        steerable != 0,
        run_timeout_for_mode(state.run_timeout, "worktree"),
        progress_timeout_for_mode(state.progress_timeout, "worktree"),
        governed_by_classifier,
        model,
        None,
        route,
        // No job MCP: `after_gate_failed` only ever corrects a run outside jobs.
        None,
        max_turns,
    );
    Ok(correction)
}

/// What `write_correction` writes, read and built before its transaction opens.
pub(super) struct CorrectionDraft<'a> {
    pub(super) origin: i64,
    pub(super) root: i64,
    pub(super) project_id: &'a str,
    pub(super) wt_path: &'a str,
    pub(super) branch: &'a str,
    pub(super) prompt: &'a str,
    pub(super) now: chrono::DateTime<chrono::Utc>,
}

/// The one transaction of `resume_for_correction`: claims the lineage's single correction (the
/// UNIQUE on `judge_corrections.root_run_id`), refuses a handed-off origin, and inserts the
/// correction run, which takes over the origin's slot and worktree. Rolls back whole on a refusal.
pub(super) async fn write_correction(
    pool: &sqlx::SqlitePool,
    draft: &CorrectionDraft<'_>,
) -> Result<i64, CorrectionRefusal> {
    let (origin, root, now_text) = (draft.origin, draft.root, draft.now.to_rfc3339());
    let mut tx = pool.begin().await?;
    if let Err(error) = sqlx::query(
        "INSERT INTO judge_corrections (root_run_id, origin_run_id, project_id, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(root)
    .bind(origin)
    .bind(draft.project_id)
    .bind(&now_text)
    .execute(&mut *tx)
    .await
    {
        return Err(if is_unique_violation(&error) {
            CorrectionRefusal::AlreadyCorrected
        } else {
            error.into()
        });
    }
    // `fetch_optional`: the row may have gone since the read outside, and that is `OriginGone`.
    let successor: Option<Option<i64>> =
        sqlx::query_scalar("SELECT successor_run_id FROM runs WHERE id = ?")
            .bind(origin)
            .fetch_optional(&mut *tx)
            .await?;
    match successor {
        None => return Err(CorrectionRefusal::OriginGone),
        Some(Some(_)) => return Err(CorrectionRefusal::HandedOff),
        Some(None) => {}
    }
    if let Some(trace) =
        crate::judge::correction::lineage_trace_on(&mut tx, root, Some(draft.branch)).await?
    {
        return Err(CorrectionRefusal::Trace(trace));
    }
    if crate::judge::correction::corrections_in_last_day_on(&mut tx, draft.project_id, draft.now)
        .await?
        > crate::judge::resolve::CORRECTIONS_PER_PROJECT_PER_DAY
    {
        return Err(CorrectionRefusal::DailyCeiling);
    }
    let inserted = sqlx::query(CORRECTION_INSERT.as_str())
        .bind(draft.wt_path)
        .bind(draft.prompt)
        .bind(&now_text)
        .bind(origin)
        .execute(&mut *tx)
        .await?;
    if inserted.rows_affected() != 1 {
        return Err(CorrectionRefusal::OriginGone);
    }
    let correction = inserted.last_insert_rowid();
    let handed = sqlx::query(
        "UPDATE project_slots SET owner_id = ? WHERE owner_kind = 'run' AND owner_id = ?",
    )
    .bind(correction)
    .bind(origin)
    .execute(&mut *tx)
    .await?;
    if handed.rows_affected() == 0 {
        match crate::execution::concurrency::claim_on(
            &mut tx,
            draft.project_id,
            crate::execution::worktree::Owner::Run(correction),
        )
        .await?
        {
            crate::execution::concurrency::ClaimOutcome::Claimed(_) => {}
            crate::execution::concurrency::ClaimOutcome::Full(no_room) => {
                return Err(CorrectionRefusal::NoSlot(no_room.reason()));
            }
        }
    }
    let moved = sqlx::query(
        "UPDATE worktrees SET owner_id = ?
         WHERE owner_kind = 'run' AND owner_id = ? AND removed_at IS NULL",
    )
    .bind(correction)
    .bind(origin)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(CorrectionRefusal::NoWorktree);
    }
    sqlx::query("UPDATE judge_corrections SET correction_run_id = ? WHERE root_run_id = ?")
        .bind(correction)
        .bind(root)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(correction)
}

pub(super) async fn continue_paused_run(
    state: &AppState,
    proposal_id: i64,
    how: Continuation,
) -> Result<i64, ResumeError> {
    let proposal = crate::proposals::get(&state.pool, proposal_id)
        .await?
        .ok_or(ResumeError::ProposalNotFound)?;
    if proposal.kind != "action-approval" || proposal.status != "pending" {
        return Err(ResumeError::ProposalNotPending);
    }

    let original_run_id = proposal
        .run_id
        .ok_or(ResumeError::NotResumable("proposal has no run_id"))?;
    let session_id = proposal
        .session_id
        .clone()
        .ok_or(ResumeError::NotResumable("run has no session_id to resume"))?;
    let tool_name = proposal
        .tool_name
        .clone()
        .ok_or(ResumeError::NotResumable("proposal has no tool_name"))?;

    // A node of a job does not own the tree it is paused in — the job does, and has since before
    // this node started.
    let (job_id, stage, item_id, steerable): (Option<i64>, Option<String>, Option<i64>, i64) =
        sqlx::query_as("SELECT job_id, stage, item_id, steerable FROM runs WHERE id = ?")
            .bind(original_run_id)
            .fetch_optional(&state.pool)
            .await?
            .unwrap_or((None, None, None, 0));
    if how == Continuation::Decline && job_id.is_some() {
        return Err(ResumeError::BelongsToAJob);
    }
    // The launch brake, before the proposal or any run is written: a refusal consumes nothing, and
    // the approval can be repeated once the pause has passed. Both ways here are the owner's own
    // decision, so the launch caps do not apply; a pause or the breaker does.
    let engine = engine_of(&state.pool, original_run_id).await;
    super::limit_brake::gate_owner_approval(&state.pool, chrono::Utc::now(), &engine)
        .await
        .map_err(ResumeError::Braked)?;
    // Read here, outside the transaction opened below, because `original_task` walks the run table
    // with its own connection and doing that while holding SQLite's write lock is a deadlock
    // waiting for a busy night.
    let carried_task = original_task(&state.pool, original_run_id)
        .await
        .unwrap_or_default();
    // Item before job, and both are set at once — a node of an item IS a node of its job.
    let owner = match (item_id, job_id) {
        (Some(item_id), _) => crate::execution::worktree::Owner::Item(item_id),
        (None, Some(job_id)) => crate::execution::worktree::Owner::Job(job_id),
        (None, None) => crate::execution::worktree::Owner::Run(original_run_id),
    };

    let owned_tree = sqlx::query_as::<_, (String, String, String)>(
        "SELECT project_id, project_root, path
         FROM worktrees WHERE owner_kind = ? AND owner_id = ? AND removed_at IS NULL",
    )
    .bind(owner.kind())
    .bind(owner.id())
    .fetch_optional(&state.pool)
    .await?;

    // A run that owns no worktree is still resumable: `mode = "real"` runs in a directory the
    // caller named and has no `worktrees` row, so its tree comes from what the run recorded.
    let (wt_project_id, project_root, wt_path) = match owned_tree {
        Some(found) => found,
        None => recorded_tree_of(state, original_run_id).await?,
    };

    // Resolved before the transaction opens, because it runs git twice — reading the worktree's
    // branch and identifying the repository — and holding SQLite's write lock across a subprocess
    // would stall every other writer in the daemon.
    let queueable = match how {
        Continuation::Approve => {
            queueable_operation(state, &proposal, &wt_project_id, &wt_path).await
        }
        Continuation::Decline => None,
    };
    if let Some((_, crate::execution::vcs::Op::Push { .. })) = &queueable {
        return Err(ResumeError::NotResumable(crate::role_policy::PUSH_REFUSAL));
    }

    // The class the grant will authorize, derived before the transaction opens so a parse cannot
    // hold SQLite's write lock. Under this project's policy, not the machine's.
    let action_class = match how {
        Continuation::Decline => None,
        Continuation::Approve => {
            let policy = state
                .github
                .policy_for_project(&state.pool, &wt_project_id)
                .await;
            match crate::project::policy::shell_rules(&state.pool, &wt_project_id).await {
                Ok(rules) => proposal
                    .tool_input
                    .as_deref()
                    .and_then(|input| serde_json::from_str::<serde_json::Value>(input).ok())
                    .map(|input| {
                        crate::governance::classifier::classify(
                            &tool_name,
                            &input,
                            Some(std::path::Path::new(&wt_path)),
                            &policy,
                            &rules,
                            // Labelling an action a person has just approved, not deciding one.
                            crate::governance::classifier::Unrecognized::AsksAPerson,
                        )
                        .action_class
                    }),
                // No class, which is what this path already does for input it cannot parse — and
                // for the same reason, since the fault is the same one: a label derived from rules
                // that are not this project's is not this project's label.
                Err(error) => {
                    tracing::warn!(
                        run_id = original_run_id,
                        project_id = %wt_project_id,
                        %error,
                        "resume: could not read the project's shell rules — recording no action class"
                    );
                    None
                }
            }
        }
    };

    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = state.pool.begin().await?;

    // The proposal was read before this transaction opened, and a release, a cancel or a failure
    // can have ended the paused run since.
    let superseded = sqlx::query(
        "UPDATE runs SET status='superseded', completed_at=COALESCE(completed_at, ?)
         WHERE id=? AND status='awaiting_approval'",
    )
    .bind(&now)
    .bind(original_run_id)
    .execute(&mut *tx)
    .await?;
    if superseded.rows_affected() != 1 {
        return Err(ResumeError::NotResumable(
            "the paused run is no longer awaiting approval",
        ));
    }
    // Recorded here and its cause completed once the successor has an id, both inside `tx`.
    let superseded_seq = crate::transition::record(
        &mut *tx,
        "run",
        original_run_id,
        Some("awaiting_approval"),
        "superseded",
        "supersede",
        Some(original_run_id),
    )
    .await?;
    // Admitted inside this transaction, and that is the whole reason `submit_on` exists.
    let queued_request_id = match &queueable {
        Some((repo, op)) => Some(
            crate::execution::vcs::submit_on(
                &mut *tx,
                repo,
                op,
                crate::execution::vcs::Origin::Human,
            )
            .await?,
        ),
        None => None,
    };

    // The run is told which of the two happened, because the two ask opposite things of it.
    let note = match (how, queued_request_id, &queueable) {
        (Continuation::Decline, _, _) => CONTINUING_WITHOUT_IT.to_owned(),
        (Continuation::Approve, Some(request_id), Some((_, op))) => {
            let kind = op.kind();
            format!(
                "A previously paused autonomous run has been resumed after approval of proposal #{proposal_id}. The {tool_name} action you attempted is NOT authorized for you to perform: the {kind} it asked for has been handed to the daemon's git queue as request #{request_id}, which serialises every git operation on this repository and will carry it out for you. Do not attempt it again. Continue with the rest of the task."
            )
        }
        // `queued_request_id` is `Some` exactly when `queueable` is, and they are matched together
        // rather than one of them being unwrapped inside the other's arm — so the impossible
        // pairing has to be written out, and what it does is fall back to authorizing.
        (Continuation::Approve, _, _) => {
            resume_instruction(proposal_id, &tool_name, proposal.tool_input.as_deref())
        }
    };

    // The note is what CHANGED; the task is what the run is still for, and the row has to carry
    // both.
    let prompt = if carried_task.trim().is_empty() {
        note
    } else {
        format!("{note}\n\n{RESUMED_TASK_HEADER}\n{carried_task}")
    };

    // The resume carries the node's identity forward.
    let insert = match how {
        Continuation::Approve => RESUME_INSERT.as_str(),
        Continuation::Decline => DECLINE_INSERT.as_str(),
    };
    let result = sqlx::query(insert)
        .bind(&wt_project_id)
        .bind(&wt_path)
        .bind(&prompt)
        .bind(&session_id)
        .bind(&now)
        .bind(job_id)
        .bind(stage.as_deref())
        .bind(item_id)
        .bind(steerable)
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    let resume_id = result.last_insert_rowid();
    // The supersede is a run-to-run change, so its cause names the successor.
    crate::transition::name_successor(&mut *tx, superseded_seq, resume_id).await?;
    // An approval is only half-delivered until the launch below runs, and the launch is after the
    // commit. A decline is not marked: what it records is a refusal, not a grant to lose.
    if how == Continuation::Approve {
        sqlx::query("UPDATE runs SET pending_resume_proposal_id = ? WHERE id = ?")
            .bind(proposal_id)
            .bind(resume_id)
            .execute(&mut *tx)
            .await?;
    }
    // The paused run names its continuation, so every reader that walks `successor_run_id` (the
    // lineage walk, the brief's chain end) follows an approval the same way it follows a handoff.
    let reason = match how {
        Continuation::Approve => crate::handoff::SuccessorReason::ApprovalApproved,
        Continuation::Decline => crate::handoff::SuccessorReason::ApprovalDeclined,
    };
    sqlx::query("UPDATE runs SET successor_run_id = ?, successor_reason = ? WHERE id = ?")
        .bind(resume_id)
        .bind(reason.as_wire())
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    // The hand-over is a no-op for a job's tree, and must be: the job owns it, and moving ownership
    // to this one node would let the GC collect it the moment that node finished — with the rest of
    // the queue still to run in it.
    sqlx::query("UPDATE worktrees SET owner_id=? WHERE owner_kind='run' AND owner_id=?")
        .bind(resume_id)
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    // The slot follows the tree, and is a no-op for a job's for the same reason — hence the same
    // `owner_kind = 'run'` filter.
    sqlx::query("UPDATE project_slots SET owner_id=? WHERE owner_kind='run' AND owner_id=?")
        .bind(resume_id)
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    // The item follows its node.
    sqlx::query("UPDATE job_nodes SET run_id = ? WHERE run_id = ?")
        .bind(resume_id)
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    // And the tree node bound to it, or the resume is not read as a node run.
    crate::work_nodes::rebind_run(&mut tx, original_run_id, resume_id).await?;
    // The conflict follows its resolver, for the same reason as the hand-overs above and in the
    // same shape.
    sqlx::query("UPDATE vcs_requests SET resolution_run_id = ? WHERE resolution_run_id = ?")
        .bind(resume_id)
        .bind(original_run_id)
        .execute(&mut *tx)
        .await?;
    // One row either way, and it carries both keys because the two columns answer different
    // questions about it.
    match how {
        Continuation::Approve => {
            sqlx::query(
                "INSERT INTO action_grants (run_id, tool_name, tool_input, action_class, proposal_id, created_at, consumed_at, queued_request_id)
                 VALUES (?, ?, ?, ?, ?, ?, NULL, ?)",
            )
            .bind(resume_id)
            .bind(&tool_name)
            .bind(proposal.tool_input.as_deref())
            .bind(action_class)
            .bind(proposal_id)
            .bind(&now)
            .bind(queued_request_id)
            .execute(&mut *tx)
            .await?;
        }
        Continuation::Decline => {
            let root: i64 =
                sqlx::query_scalar("SELECT COALESCE(lineage_root_id, id) FROM runs WHERE id = ?")
                    .bind(original_run_id)
                    .fetch_one(&mut *tx)
                    .await?;
            crate::proposals::record_declined_action_on(
                &mut tx,
                root,
                &tool_name,
                proposal.tool_input.as_deref(),
                proposal_id,
            )
            .await?;
        }
    }
    // Compare-and-set on the state this resume was authorised from, like every other writer of a
    // proposal decision (`proposals::transition`, `worktree::release`).
    let decided = match how {
        Continuation::Approve => "approved",
        // `proposals.status` has no CHECK (migration 0010), so it enters only here.
        Continuation::Decline => "declined",
    };
    let approved = sqlx::query(
        "UPDATE proposals SET status = ?, decided_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(decided)
    .bind(&now)
    .bind(proposal_id)
    .execute(&mut *tx)
    .await?;
    if approved.rows_affected() != 1 {
        // Rolls back by dropping `tx`: the supersede, the resume row, the worktree hand-over and
        // the grant all disappear with it, so a lost race leaves nothing half-applied.
        return Err(ResumeError::ProposalNotPending);
    }
    crate::transition::record(
        &mut *tx,
        "proposal",
        proposal_id,
        Some("pending"),
        decided,
        "decided",
        Some(resume_id),
    )
    .await?;
    let note = match (how, queued_request_id, &queueable) {
        (Continuation::Decline, _, _) => {
            format!("declined the action only; the run continues as run {resume_id}")
        }
        (Continuation::Approve, Some(request_id), Some((_, op))) => {
            let kind = op.kind();
            format!("approved; {kind} queued as vcs request {request_id}; resume run {resume_id}")
        }
        (Continuation::Approve, _, _) => format!("approved; resume run {resume_id}"),
    };
    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, 'pending', ?, ?, ?)",
    )
    .bind(proposal_id)
    .bind(decided)
    .bind(&note)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    // The paused run left `awaiting_approval` (now `superseded`) and its successor is `running`.
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
    // A superseded run is over: its task claims go back, like any run that ended. Neither
    // `finalize_termination` nor the supervisor sees this transition (the run had already paused).
    crate::execution::runs::lifecycle::release_claims_of_run(&state.pool, original_run_id).await;

    // The resume continues the paused run's work, so it keeps the tools that run was frozen with,
    // like the handoff successor (`prepare_handoff_successor`).
    if let Err(error) = crate::loadout::carry(&state.pool, original_run_id, resume_id).await {
        tracing::warn!(run_id = resume_id, %error, "could not carry a run's loadout");
    }

    // After the commit, because the resume row does not exist to be UPDATEd before it.
    let daemon_token = mint_run_token(&state.pool, resume_id).await;
    let rules = crate::project::rules::autopilot(&wt_project_id);
    let max_turns = rules.as_ref().ok().and_then(|rules| rules.max_turns);
    let gate_config = GateConfig::of_project(&wt_project_id, &project_root);
    // Asked again against the worktree being resumed rather than inherited, because it is a fresh
    // launch into a tree that has since been worked in: the run it continues may have rewritten the
    // very settings file this reads.
    let governed_by_classifier = classifier_governs_tools(
        "worktree",
        crate::execution::runner::ToolPolicy::Unrestricted,
        Some(std::path::Path::new(&wt_path)),
    );
    // Read before the launch closure, which is sync.
    let vip = job_id.is_some() && super::run_is_vip(&state.pool, resume_id).await;
    // A resumed job node keeps its handoff directory: it is the same node, in the same tree,
    // finishing the same item, and the review node after it still reads `plan.json` from there.
    let mut child_env = run_env(
        &daemon_token,
        resume_id,
        job_id
            .map(|_| {
                std::path::PathBuf::from(&wt_path).join(crate::execution::worktree::ARTIFACTS_DIR)
            })
            .as_deref(),
        crate::speed::Capacity::solo(),
        vip,
    );
    crate::resources::caches::apply_project_opt_out(
        &mut child_env,
        std::path::Path::new(&project_root),
    );
    // Taken before `prompt` moves into the launch.
    let prompt_for_route = prompt.clone();
    // Asked like any launch, but as a resume: only the runner that holds the session is eligible,
    // and the advice is recorded in shadow and never applied (`route_advice::resolve`).
    let route = Some(crate::models::route_advice::RouteQuery {
        task: prompt_for_route,
        stage,
        item: None,
        resume: true,
        restrict_runners: None,
        pin: None,
        judged_later: false,
        effort: None,
        codex_profile: None,
    });
    // The resume row carries the node's stage and failed models forward, so an approved plan node
    // resumes on the plan model and an escalated one stays escalated.
    let model = crate::models::route_advice::launch_model(
        &state.pool,
        resume_id,
        state.runner.as_ref(),
        route.as_ref(),
    )
    .await;
    // This launch is the owner's answer, so the exec gate holds it to a pause and not to the caps.
    super::limit_brake::in_owner_approval(|| {
        spawn_run(
            state,
            state.runner.clone(),
            resume_id,
            prompt,
            Some(wt_project_id),
            Some(std::path::PathBuf::from(&wt_path)),
            // A resume is never planning: it continues approved autopilot work. So the rung is the
            // classifier's or none at all.
            if governed_by_classifier {
                crate::execution::runner::Permission::Bypass
            } else {
                crate::execution::runner::Permission::Default
            },
            Some(session_id.clone()),
            session_id,
            false,
            Some((
                "worktree_run_completed".to_owned(),
                format!("resumed run completed on nucleos/run-{original_run_id}"),
            )),
            gate_config,
            1,
            // A resume continues an approved worktree run, which is autopilot work: the hook and the
            // classifier govern it, exactly as they governed the run being resumed.
            crate::execution::runner::ToolPolicy::Unrestricted,
            child_env,
            // Inherited from the run being resumed, like the handoff successor's. The row above carries
            // the same value, so the launch listens exactly when `post_run_message` will admit a turn.
            steerable != 0,
            // A resume is a worktree run, so it gets the worktree clock — the same one the run it
            // continues was given.
            run_timeout_for_mode(state.run_timeout, "worktree"),
            // And the worktree silence deadline, for the same reason: a resume goes straight back into
            // the work its predecessor was doing, which on this workspace means compiling.
            progress_timeout_for_mode(state.progress_timeout, "worktree"),
            governed_by_classifier,
            model,
            None,
            route,
            JobNodeMcp::for_run(resume_id, job_id),
            max_turns,
        )
    });

    Ok(resume_id)
}

/// Why a resume that never ran ended (its `stderr`), and the `failure_reason` of a git request its
/// approval had queued, when the approval is handed back.
const RESUME_NEVER_STARTED_REASON: &str =
    "the daemon stopped before the approved run resumed; the approval is back with the owner";

/// Startup: hands back every approval whose resume run was committed and never launched.
/// `continue_paused_run` commits the approval and only then starts the CLI.
pub(super) async fn return_unspawned_resumes(pool: &sqlx::SqlitePool) -> Result<u64, sqlx::Error> {
    let stranded: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT id, pending_resume_proposal_id, project_id FROM runs
         WHERE status = 'running' AND pending_resume_proposal_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut returned = 0;
    for (resume_id, proposal_id, project_id) in stranded {
        match return_unspawned_resume(pool, resume_id, proposal_id).await {
            Ok(true) => {
                returned += 1;
                let _ = crate::feed::append(
                    pool,
                    project_id.as_deref(),
                    "run_interrupted",
                    &format!(
                        "resume never started before the restart; approval #{proposal_id} is waiting for the owner again"
                    ),
                    Some(resume_id),
                    Some(&crate::feed::run_subject(pool, resume_id).await),
                )
                .await;
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(
                run_id = resume_id,
                proposal_id,
                %error,
                "could not hand an unlaunched resume's approval back; it is interrupted instead"
            ),
        }
    }
    if returned > 0 {
        nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
        nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    }
    Ok(returned)
}

/// One resume, one transaction: `continue_paused_run`'s hand-overs undone, so every reader finds
/// the state the approval was given from. `Ok(false)` when the row is not what an unlaunched resume
/// looks like, and then nothing is written.
async fn return_unspawned_resume(
    pool: &sqlx::SqlitePool,
    resume_id: i64,
    proposal_id: i64,
) -> Result<bool, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    // The paused run is the one the proposal names AND the one this resume continues; anything else
    // is a row this pass does not understand, and is left to the ordinary interrupt.
    let original: Option<i64> = sqlx::query_scalar(
        "SELECT runs.id FROM proposals JOIN runs ON runs.id = proposals.run_id
         WHERE proposals.id = ? AND proposals.kind = 'action-approval'
           AND proposals.status = 'approved'
           AND runs.status = 'superseded' AND runs.successor_run_id = ?",
    )
    .bind(proposal_id)
    .bind(resume_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(original) = original else {
        return Ok(false);
    };
    // Still queued, it is withdrawn with the approval, or approving again would queue it twice.
    let queued: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT queued_request_id FROM action_grants WHERE run_id = ? AND proposal_id = ?",
    )
    .bind(resume_id)
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(Some(request_id)) = queued {
        let withdrawn = sqlx::query(
            "UPDATE vcs_requests SET status = 'cancelled', finished_at = ?, failure_reason = ?
             WHERE id = ? AND status = 'queued'",
        )
        .bind(&now)
        .bind(RESUME_NEVER_STARTED_REASON)
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        if withdrawn.rows_affected() != 1 {
            tracing::warn!(
                run_id = resume_id,
                request_id,
                "an unlaunched resume's queued git request already left the queue; not asking again"
            );
            return Ok(false);
        }
        crate::transition::record(
            &mut *tx,
            "vcs_request",
            request_id,
            Some("queued"),
            "cancelled",
            "resume_never_started",
            Some(resume_id),
        )
        .await?;
    }
    let ended = sqlx::query(
        "UPDATE runs SET status = 'interrupted', completed_at = ?, stderr = ?,
                pending_resume_proposal_id = NULL
         WHERE id = ? AND status = 'running' AND pending_resume_proposal_id = ?",
    )
    .bind(&now)
    .bind(RESUME_NEVER_STARTED_REASON)
    .bind(resume_id)
    .bind(proposal_id)
    .execute(&mut *tx)
    .await?;
    if ended.rows_affected() != 1 {
        return Ok(false);
    }
    crate::transition::record(
        &mut *tx,
        "run",
        resume_id,
        Some("running"),
        "interrupted",
        "resume_never_started",
        Some(resume_id),
    )
    .await?;
    // `completed_at` keeps the pause time, as the supersede kept it.
    let restored = sqlx::query(
        "UPDATE runs SET status = 'awaiting_approval', successor_run_id = NULL,
                successor_reason = NULL
         WHERE id = ? AND status = 'superseded' AND successor_run_id = ?",
    )
    .bind(original)
    .bind(resume_id)
    .execute(&mut *tx)
    .await?;
    if restored.rows_affected() == 1 {
        crate::transition::record(
            &mut *tx,
            "run",
            original,
            Some("superseded"),
            "awaiting_approval",
            "resume_never_started",
            Some(original),
        )
        .await?;
    }
    // The hand-overs back, in `continue_paused_run`'s order and with its filters: the tree and the
    // slot (a no-op for a job's), the job node, the tree node, and a conflict resolution.
    sqlx::query("UPDATE worktrees SET owner_id = ? WHERE owner_kind = 'run' AND owner_id = ?")
        .bind(original)
        .bind(resume_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE project_slots SET owner_id = ? WHERE owner_kind = 'run' AND owner_id = ?")
        .bind(original)
        .bind(resume_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE job_nodes SET run_id = ? WHERE run_id = ?")
        .bind(original)
        .bind(resume_id)
        .execute(&mut *tx)
        .await?;
    // The unlaunched resume keeps its history row: it was a run of the node, one that never ran.
    crate::work_nodes::rebind_run(&mut tx, resume_id, original).await?;
    sqlx::query("UPDATE vcs_requests SET resolution_run_id = ? WHERE resolution_run_id = ?")
        .bind(original)
        .bind(resume_id)
        .execute(&mut *tx)
        .await?;
    // The grant belonged to a run that never ran and is now terminal, so it authorizes nothing; it
    // stays as the record of what the first approval minted. Re-approving mints a fresh one.
    let reopened = sqlx::query(
        "UPDATE proposals SET status = 'pending', decided_at = NULL
         WHERE id = ? AND status = 'approved'",
    )
    .bind(proposal_id)
    .execute(&mut *tx)
    .await?;
    if reopened.rows_affected() != 1 {
        return Ok(false);
    }
    crate::transition::record(
        &mut *tx,
        "proposal",
        proposal_id,
        Some("approved"),
        "pending",
        "launch_refused",
        Some(original),
    )
    .await?;
    sqlx::query(
        "INSERT INTO proposal_events (proposal_id, from_status, to_status, note, at)
         VALUES (?, 'approved', 'pending', ?, ?)",
    )
    .bind(proposal_id)
    .bind(format!(
        "resume run {resume_id} never started before the daemon stopped; approve again to continue"
    ))
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod unspawned_resume_tests {
    use std::time::Duration;

    use crate::execution::runs::testkit::{seed_real_worktree_approval, test_state_with_runner};
    use crate::state::AppState;

    /// Approves, then kills the launch before it runs: a daemon that died after the commit and
    /// before the CLI. `#[tokio::test]` is current-thread and `continue_paused_run` returns right
    /// after `spawn_run` without awaiting, so the launch task has not been polled yet.
    async fn approve_without_launching(state: &AppState, proposal_id: i64) -> i64 {
        let resume_id =
            super::continue_paused_run(state, proposal_id, super::Continuation::Approve)
                .await
                .unwrap();
        let handle = state
            .run_handles
            .lock()
            .unwrap()
            .remove(&resume_id)
            .expect("the resume's launch was registered");
        handle.abort();
        resume_id
    }

    async fn original_of(state: &AppState, proposal_id: i64) -> i64 {
        sqlx::query_scalar("SELECT run_id FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn status_of(state: &AppState, run_id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn proposal_status(state: &AppState, proposal_id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM proposals WHERE id = ?")
            .bind(proposal_id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    /// Binds a tree node to `run_id`, as a launch does.
    async fn bind_node(state: &AppState, run_id: i64) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, session_id, created_at, updated_at)
             VALUES ('n-resume', 'n-resume', 0, 'leaf', 't', 'g', 'running', ?,
                     (SELECT session_id FROM runs WHERE id = ?),
                     '2026-10-19T00:00:00Z', '2026-10-19T00:00:00Z')",
        )
        .bind(run_id.to_string())
        .bind(run_id)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES ('n-resume', ?)")
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    /// The node is bound to `run_id` with that run's session, and its history is `history`.
    async fn assert_node_on(state: &AppState, run_id: i64, history: &[i64]) {
        let (bound, matches): (String, bool) = sqlx::query_as(
            "SELECT n.run_id, n.session_id IS r.session_id FROM work_nodes n, runs r
             WHERE n.id = 'n-resume' AND r.id = ?",
        )
        .bind(run_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!((bound, matches), (run_id.to_string(), true));
        let rows: Vec<i64> = sqlx::query_scalar(
            "SELECT run_id FROM work_node_runs WHERE node_id = 'n-resume' ORDER BY run_id",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert_eq!(rows, history);
    }

    #[tokio::test]
    async fn an_approved_or_declined_resume_takes_the_tree_node() {
        for how in [super::Continuation::Approve, super::Continuation::Decline] {
            let (state, _runner) =
                test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600))
                    .await;
            let (proposal_id, _branch, _container) =
                seed_real_worktree_approval(&state, "cargo build").await;
            let original = original_of(&state, proposal_id).await;
            bind_node(&state, original).await;

            let resume_id = super::continue_paused_run(&state, proposal_id, how)
                .await
                .unwrap();

            assert_node_on(&state, resume_id, &[original, resume_id]).await;
        }
    }

    #[tokio::test]
    async fn an_unlaunched_resume_hands_the_tree_node_back() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let original = original_of(&state, proposal_id).await;
        bind_node(&state, original).await;
        let resume_id = approve_without_launching(&state, proposal_id).await;
        assert_node_on(&state, resume_id, &[original, resume_id]).await;

        crate::execution::runs::reconcile_orphaned_runs(&state.pool)
            .await
            .unwrap();

        assert_node_on(&state, original, &[original, resume_id]).await;
    }

    #[tokio::test]
    async fn an_approval_records_the_run_to_run_supersede_with_the_successor_in_the_cause() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let original = original_of(&state, proposal_id).await;

        let resume_id = approve_without_launching(&state, proposal_id).await;

        let rows = crate::transition::list_since(&state.pool, 0, 50)
            .await
            .unwrap();
        let supersede = rows
            .iter()
            .find(|row| row.entity_kind == "run" && row.entity_id == original.to_string())
            .expect("the supersede is on the log");
        assert_eq!(supersede.from_state.as_deref(), Some("awaiting_approval"));
        assert_eq!(supersede.to_state, "superseded");
        assert_eq!(supersede.cause, format!("supersede:run:{resume_id}"));
    }

    #[tokio::test]
    async fn a_resume_that_never_launched_goes_back_to_awaiting_approval() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let original = original_of(&state, proposal_id).await;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO jobs (id, project_id, project_root, status, max_items, created_at)
             VALUES (9601, 'proj', 'C:/somewhere', 'running', 5, ?)",
        )
        .bind(&now)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, run_id)
             VALUES (9601, 'implement', 0, 'an item', 'running', ?)",
        )
        .bind(original)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('proj', 0, 'run', ?, ?)",
        )
        .bind(original)
        .bind(&now)
        .execute(&state.pool)
        .await
        .unwrap();

        let resume_id = approve_without_launching(&state, proposal_id).await;
        assert_eq!(status_of(&state, resume_id).await, "running");
        assert_eq!(status_of(&state, original).await, "superseded");

        crate::execution::runs::reconcile_orphaned_runs(&state.pool)
            .await
            .unwrap();

        assert_eq!(status_of(&state, original).await, "awaiting_approval");
        assert_eq!(status_of(&state, resume_id).await, "interrupted");
        assert_eq!(proposal_status(&state, proposal_id).await, "pending");
        let (successor, decided_at): (Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT runs.successor_run_id, proposals.decided_at
             FROM runs JOIN proposals ON proposals.run_id = runs.id WHERE proposals.id = ?",
        )
        .bind(proposal_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!((successor, decided_at), (None, None));
        let reason: Option<String> =
            sqlx::query_scalar("SELECT successor_reason FROM runs WHERE id = ?")
                .bind(original)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            reason, None,
            "a returned resume leaves no reason for a link that is gone"
        );
        let marker: Option<i64> =
            sqlx::query_scalar("SELECT pending_resume_proposal_id FROM runs WHERE id = ?")
                .bind(resume_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(marker, None);
        let tree_owner: i64 =
            sqlx::query_scalar("SELECT owner_id FROM worktrees WHERE owner_kind = 'run'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let slot_owner: i64 =
            sqlx::query_scalar("SELECT owner_id FROM project_slots WHERE project_id = 'proj'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let (node_run, node_status): (i64, String) =
            sqlx::query_as("SELECT run_id, status FROM job_nodes WHERE job_id = 9601")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            (tree_owner, slot_owner, node_run, node_status.as_str()),
            (original, original, original, "running"),
            "the tree, the slot and the job node follow the paused run back"
        );

        // The rest of the startup pass leaves a run with a pending proposal alone.
        assert_eq!(
            crate::execution::runs::reconcile_stranded_approvals(&state.pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            crate::proposals::expire_orphaned_approvals(&state.pool)
                .await
                .unwrap(),
            0
        );
        assert_eq!(status_of(&state, original).await, "awaiting_approval");

        let again = super::continue_paused_run(&state, proposal_id, super::Continuation::Approve)
            .await
            .unwrap();
        assert_ne!(again, resume_id);
        assert_eq!(status_of(&state, original).await, "superseded");
    }

    /// A resume whose CLI did launch is an ordinary run: a restart interrupts it and the approval
    /// it was given stays given.
    #[tokio::test]
    async fn a_resume_that_launched_is_interrupted_and_keeps_its_approval() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(30)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let original = original_of(&state, proposal_id).await;

        let resume_id =
            super::continue_paused_run(&state, proposal_id, super::Continuation::Approve)
                .await
                .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let marker: Option<i64> =
                sqlx::query_scalar("SELECT pending_resume_proposal_id FROM runs WHERE id = ?")
                    .bind(resume_id)
                    .fetch_one(&state.pool)
                    .await
                    .unwrap();
            if marker.is_none() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the launch never cleared the mark"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The daemon dies mid-run: the task goes, the row stays `running`.
        if let Some(handle) = state.run_handles.lock().unwrap().remove(&resume_id) {
            handle.abort();
        }
        assert_eq!(status_of(&state, resume_id).await, "running");

        crate::execution::runs::reconcile_orphaned_runs(&state.pool)
            .await
            .unwrap();

        assert_eq!(status_of(&state, resume_id).await, "interrupted");
        assert_eq!(status_of(&state, original).await, "superseded");
        assert_eq!(proposal_status(&state, proposal_id).await, "approved");
    }

    /// A resume that already ended is untouched even while it still carries the mark (a launch the
    /// router refused ends `failed` before the mark is cleared).
    #[tokio::test]
    async fn a_finished_resume_is_untouched() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let original = original_of(&state, proposal_id).await;
        let resume_id = approve_without_launching(&state, proposal_id).await;
        sqlx::query("UPDATE runs SET status = 'failed' WHERE id = ?")
            .bind(resume_id)
            .execute(&state.pool)
            .await
            .unwrap();

        crate::execution::runs::reconcile_orphaned_runs(&state.pool)
            .await
            .unwrap();

        assert_eq!(status_of(&state, resume_id).await, "failed");
        assert_eq!(status_of(&state, original).await, "superseded");
        assert_eq!(proposal_status(&state, proposal_id).await, "approved");
    }
}

#[cfg(test)]
mod wake_tests {
    use std::time::Duration;

    use crate::execution::runs::testkit::{seed_real_worktree_approval, test_state_with_runner};

    /// An approved resume supersedes the paused run and starts its successor, then wakes the runs
    /// topic. The wake bus is process-global, so the assertion is `>= 1`, never an exact delta.
    #[tokio::test]
    async fn wake_signal_continue_paused_run_bumps_runs() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (proposal_id, _branch, _container) =
            seed_real_worktree_approval(&state, "cargo build").await;
        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        let before = *rx.borrow();

        let resume_id =
            super::continue_paused_run(&state, proposal_id, super::Continuation::Approve)
                .await
                .unwrap();

        assert!(resume_id > 0);
        assert!(rx.borrow().wrapping_sub(before) >= 1);
        let superseded: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE status = 'superseded'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(superseded, 1, "the signal follows the committed write");
    }
}
