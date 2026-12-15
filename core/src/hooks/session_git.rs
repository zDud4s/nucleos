//! Deciding a session's own git operations: whether a queue operation may run, and why not.

use super::*;
use crate::role_policy;

/// The answer of the session-git route: a [`Decision`] plus, when the operation was queued, which
/// request it became and whether that request had reached a final state by the time of the answer.
/// Both extras are absent for every answer that did not queue anything, so those keep the exact
/// two-field shape the hook script already reads.
#[derive(Serialize, Deserialize)]
pub struct SessionGitDecision {
    pub decision: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
}

impl From<Decision> for SessionGitDecision {
    fn from(decision: Decision) -> Self {
        Self {
            decision: decision.decision,
            reason: decision.reason,
            request_id: None,
            settled: None,
        }
    }
}

/// How long the session-git route waits for a queued request to settle before answering. The
/// hook's `urlopen` gives the daemon 30s; an answer that over-runs that fails closed as "daemon
/// unreachable", which is why this stays well under it.
pub const SESSION_SETTLE_WAIT: Duration = Duration::from_secs(20);

/// The ceiling for the whole decision, probes and submit included. The settle wait is cut down to
/// whatever of this is left, so the answer still lands inside the hook's 30s timeout.
pub(super) const SESSION_DECISION_BUDGET: Duration = Duration::from_secs(25);

/// A valid branch name that only stands in while a segment's SHAPE is matched, before the branch
/// it really runs on has been read. Never reaches an op that is queued.
pub(super) const QUEUE_OP_PROBE_BRANCH: &str = "probe";

/// The six parsers, in the order the session gate asks them, for one segment.
pub(super) fn queue_op(segment: &str, branch: &str) -> Option<crate::execution::vcs::Op> {
    crate::execution::vcs::merge_from_command(segment, branch)
        .or_else(|| crate::execution::vcs::push_from_command(segment, branch))
        .or_else(|| crate::execution::vcs::tag_from_command(segment, branch))
        .or_else(|| crate::execution::vcs::fetch_from_command(segment))
        .or_else(|| crate::execution::vcs::branch_delete_from_command(segment))
        .or_else(|| crate::execution::vcs::branch_discard_from_command(segment))
        .or_else(|| crate::execution::vcs::worktree_discard_from_command(segment))
        .or_else(|| crate::execution::vcs::rebase_from_command(segment, branch))
}

/// Whether `target` (the checkout a command names) is the checkout the session itself stands in.
/// Fails closed: a session cwd that is not a working tree, or a path that cannot be compared,
/// is not "own".
pub(super) async fn own_checkout(target: &Path, session_cwd: &Path, deadline: Instant) -> bool {
    let Ok(own) = crate::execution::git_exec::toplevel(session_cwd, deadline).await else {
        return false;
    };
    match (
        tokio::fs::canonicalize(target).await,
        tokio::fs::canonicalize(&own).await,
    ) {
        (Ok(target), Ok(own)) => target == own,
        _ => false,
    }
}

/// The prefix on a merge that says the session needs the base's code, so the sync is queued.
const NEEDS_BASE: &str = "NUCLEOS_NEEDS_BASE=1";

/// Whether [`NEEDS_BASE`] is written in front of the segment that gets queued: the first one in
/// the line that the parsers recognise. The readers strip assignments, so it is read off the text
/// before that segment, back to the previous shell operator.
fn asks_for_base(command: &str) -> bool {
    let queued = crate::execution::vcs::shell_segments(command)
        .into_iter()
        .find(|segment| {
            crate::execution::vcs::directed_segments(segment)
                .iter()
                .any(|one| queue_op(&one.command, QUEUE_OP_PROBE_BRANCH).is_some())
        });
    let Some(segment) = queued else {
        return false;
    };
    // `segment` is a slice of `command`, so its address says where it starts.
    let start = (segment.as_ptr() as usize).wrapping_sub(command.as_ptr() as usize);
    command
        .get(..start)
        .unwrap_or_default()
        .rsplit(['\n', ';', '&', '|', '(', ')'])
        .next()
        .is_some_and(|own| own.split_whitespace().any(|word| word == NEEDS_BASE))
}

/// Why `op` is a sync nobody needs: the integration branch merged into a `fix/` or `spec/` branch
/// it does not conflict with. Landing does a real merge, so such a branch need not contain its base.
/// `None` queues the merge, and is also the answer to anything that cannot be found out.
async fn needless_sync(
    state: &AppState,
    project_id: &str,
    root: &Path,
    op: &crate::execution::vcs::Op,
    deadline: Instant,
) -> Option<String> {
    let crate::execution::vcs::Op::Merge { source, target } = op else {
        return None;
    };
    let (source, target) = (source.as_str(), target.as_str());
    if !(target.starts_with("fix/") || target.starts_with("spec/")) {
        return None;
    }
    let base = crate::execution::land::integration_branch(&state.pool, project_id, root, deadline)
        .await
        .ok()?;
    if base.as_str() != source {
        return None;
    }
    // `merge-tree` writes no ref and no working file; exit 0 is the only proof of a clean merge.
    let ours = format!("refs/heads/{target}");
    let theirs = format!("refs/heads/{source}");
    let args = ["merge-tree", "--write-tree", &ours, &theirs].map(std::ffi::OsStr::new);
    let left = deadline.saturating_duration_since(Instant::now());
    let probe = crate::execution::git_exec::run_git(root, &args, left)
        .await
        .ok()?;
    probe.succeeded().then(|| {
        format!(
            "Nothing was queued: syncing `{source}` into `{target}` is unnecessary. The two merge \
             cleanly and landing does a real merge, so the branch does not need to contain \
             `{source}` to land. If this session really needs the base's code (for example a gate \
             is red because of a fix that is only on `{source}`), re-run the command prefixed with \
             `{NEEDS_BASE}`."
        )
    })
}

#[derive(Deserialize)]
pub struct SessionGitPayload {
    pub tool_name: String,
    #[serde(default)]
    pub tool_input: Value,
    /// Where the session is standing. Not necessarily a repository root — see `git_exec::toplevel`.
    pub cwd: String,
    /// The subagent making the call and its type, from the hook. Absent for a top-level call.
    /// Carried for the role policy; no decision reads them yet.
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    /// The hook saw subagent markers on a call that has no usable `agent_id`.
    #[serde(default)]
    pub subagent: bool,
}

/// The decision for a session nobody launched: a person's own editor, in a worktree, with no run
/// behind it.
///
/// The queue orders git operations *between sessions*, and sessions a person opens by hand carry no
/// `NUCLEOS_RUN_ID`, so `ask_daemon.py` expresses no opinion for them and git would run directly,
/// outside the queue. This route closes that.
///
/// **It answers with `deny` or with nothing, never with `allow`**: registered repo-wide, an `allow`
/// from a daemon that does not know what the person is doing would auto-approve their tools. A
/// refusal grants nothing.
///
/// **Only what the queue can actually perform is refused** — the same six parsers that decide it for
/// runs, not the classifier's much wider `pending_approval` net, which would stop a session at its
/// second command. A spelling the queue declines (`git merge --squash`, `git branch -D`) must keep
/// working directly, or it becomes impossible rather than governed.
///
/// The refusal is not a redirect: the operation is admitted here, in the daemon, the daemon waits a
/// bounded time for the queue to settle it, and the session is told how it ended — or, if it is
/// still running, that it will be told later. Answering "ask the queue yourself" would mean handing
/// every editor session the control token.
pub async fn session_git_decision(
    State(state): State<AppState>,
    Json(payload): Json<SessionGitPayload>,
) -> Json<SessionGitDecision> {
    session_git_decision_within(&state, payload, SESSION_SETTLE_WAIT).await
}

pub(super) async fn session_git_decision_within(
    state: &AppState,
    payload: SessionGitPayload,
    settle_wait: Duration,
) -> Json<SessionGitDecision> {
    let started = Instant::now();
    tracing::debug!(agent_id = ?payload.agent_id, agent_type = ?payload.agent_type, "session git: caller");
    let no_opinion = || {
        Json(SessionGitDecision::from(Decision {
            decision: "allow".to_owned(),
            reason: "not an operation this queue performs".to_owned(),
        }))
    };

    if !matches!(payload.tool_name.as_str(), "Bash" | "PowerShell") {
        return no_opinion();
    }
    let Some(command) = payload.tool_input.get("command").and_then(Value::as_str) else {
        return no_opinion();
    };
    // The role table decides whether this caller is held to the queue at all. Every role is today.
    let caller = role_policy::Caller {
        agent_id: payload.agent_id.clone(),
        agent_type: payload.agent_type.clone(),
        subagent: payload.subagent,
    };
    let role = role_policy::resolve(&state.pool, &caller, None).await;
    if !role_policy::policy(role).git_queue {
        return no_opinion();
    }

    // One deadline for the whole decision. A hook runs in front of every tool call, so this path
    // spends git subprocesses on a person's keystrokes — which is why the caller filters first and
    // only asks about commands that could possibly be queueable.
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;

    // Per SEGMENT, not per command. Every parser below matches its whole token list as an exact
    // shape, so a shell operator in front of the git call would make the match fail, and a failed
    // match here is an ALLOW (`cd repo && git merge master` would pass). The parsers are asked
    // about each command in the line rather than about the line.
    //
    // **And each segment in the directory it runs in.** The branch a merge moves must be read where
    // the segment runs, not from the session's cwd alone (`cd <worktree> && git merge master` from
    // a session on `master` would queue `master into master`). The shape is matched first with a
    // stand-in branch (the parsers only copy the branch into the op), and the real one is read
    // afterwards.
    let segments = crate::execution::vcs::directed_segments(command);
    let Some((segment, probe)) = segments.iter().find_map(|segment| {
        queue_op(&segment.command, QUEUE_OP_PROBE_BRANCH).map(|probe| (segment, probe))
    }) else {
        // Declined by the queue is not the same as fine to run by hand (else `git push --force`
        // passes). A spelling that still writes something other sessions share is refused with
        // NOTHING queued, because the queue cannot perform that spelling either. Per segment.
        let Some(reason) = crate::execution::vcs::shell_segments(command)
            .into_iter()
            .find_map(crate::execution::vcs::unqueueable_but_shared)
        else {
            return no_opinion();
        };
        // Standing outside a working tree, so no git command from here reaches a repository this
        // queue serves. Silence rather than refusal: this hook is registered for one repository and
        // a session that has wandered out of it is not the case being governed.
        if crate::execution::git_exec::toplevel(Path::new(&payload.cwd), deadline)
            .await
            .is_err()
        {
            return no_opinion();
        }
        return Json(deny_with(&reason).into());
    };

    let kind = probe.kind();
    let cwd = match &segment.dir {
        crate::execution::vcs::SegmentDir::Session => std::path::PathBuf::from(&payload.cwd),
        crate::execution::vcs::SegmentDir::Steps(steps) => {
            crate::execution::vcs::resolve_segment_dir(Path::new(&payload.cwd), steps)
        }
        crate::execution::vcs::SegmentDir::Unfollowable(how) => {
            return Json(
                deny_with(&format!(
                    "{kind} goes through the queue, and the queue has to know which branch it \
                     moves — but this line changes directory with {how}, which this hook does not \
                     follow, so performing it from the session's own directory could move a branch \
                     nobody named. Nothing was queued. Name the directory plainly: \
                     `git -C <dir> {}` or `cd <dir> && {}`.",
                    segment.command.trim_start_matches("git ").trim(),
                    segment.command.trim(),
                ))
                .into(),
            );
        }
    };
    let explicit = segment.dir != crate::execution::vcs::SegmentDir::Session;
    let root = match crate::execution::git_exec::toplevel(&cwd, deadline).await {
        Ok(root) => root,
        // An explicit `cd`/`-C` into something that is not a working tree is a mistake to report,
        // not a session that wandered off; falling silent would let it run by hand.
        Err(reason) if explicit => {
            return Json(deny_with(&format!("{kind} goes through the queue, and {reason}")).into());
        }
        Err(_) => return no_opinion(),
    };
    let branch = match crate::execution::git_exec::current_branch(&root, deadline).await {
        Ok(branch) => branch,
        Err(reason) if explicit => {
            return Json(deny_with(&format!("{kind} goes through the queue, and {reason}")).into());
        }
        Err(_) => return no_opinion(),
    };
    let Some(mut op) = queue_op(&segment.command, &branch) else {
        // The shape matched with the stand-in and not with the real branch: the parsers refuse only
        // a detached HEAD on that ground, and it names no branch the queue could move.
        return Json(
            deny_with(&format!(
                "{kind} goes through the queue, and {} is on a detached HEAD, which names no \
                 branch the queue can move. Nothing was queued.",
                root.display()
            ))
            .into(),
        );
    };

    // A rebase carries the worktree it was asked from, so the executor can tell the requester's own
    // checkout from somebody else's when the project grants `rebase-own-worktree`. Only this hook
    // stamps it, and it withdraws the stamp below when the grant's roles or depth do not cover the
    // requester.
    //
    // **Stamped only when the command targets the session's OWN checkout** (the top level of the
    // session's cwd). `git -C <another worktree> rebase ...` names somebody else's directory, and
    // stamping that would let the executor rewrite it as "the requester's own"; it is left `None`
    // so the normal holder block applies.
    if let crate::execution::vcs::Op::Rebase { worktree, .. } = &mut op
        && own_checkout(&root, Path::new(&payload.cwd), deadline).await
    {
        *worktree = Some(root.to_string_lossy().into_owned());
    }

    // A push is accepted only from the owner's top-level session.
    if matches!(op, crate::execution::vcs::Op::Push { .. }) {
        let who = role_policy::resolve_requester(&state.pool, &caller, None).await;
        if !role_policy::may_push(&who) {
            return Json(deny_with(role_policy::PUSH_REFUSAL).into());
        }
    }

    // From here the command IS one the queue performs, so every remaining failure refuses rather
    // than falls through. The direction is deliberately the opposite of `runs::queueable_operation`,
    // and the two are right for opposite reasons: there, a person has already approved an action and
    // being unable to queue it must not strand them holding it; here, nobody has approved anything,
    // and falling through would hand back the very bypass this function closes.
    let project_id =
        match crate::execution::vcs::project_for_worktree(&state.pool, &root, deadline).await {
            Ok(project_id) => project_id,
            Err(reason) => {
                return Json(
                    deny_with(&format!(
                        "{} goes through the queue, and {reason}",
                        op.kind()
                    ))
                    .into(),
                );
            }
        };
    // The grant's roles/depth are judged here, where the caller is known: a declaration that does
    // not cover this requester leaves the rebase unstamped, so the executor treats it as asked from
    // nowhere in particular and blocks it. The executor separately requires the declaration itself.
    if let crate::execution::vcs::Op::Rebase { worktree, .. } = &mut op
        && worktree.is_some()
    {
        let granted = crate::project::policy::git_ops(&state.pool, &project_id)
            .await
            .into_iter()
            .find(|(kind, _)| kind == crate::execution::vcs::REBASE_OWN_WORKTREE)
            .map(|(_, permission)| permission);
        let covered = match granted {
            Some(permission) => {
                let who = role_policy::resolve_requester(&state.pool, &caller, None).await;
                permission.admits(&who)
            }
            None => false,
        };
        if !covered {
            *worktree = None;
        }
    }
    let repo = match crate::execution::vcs::resolve_repo(&state.pool, &project_id).await {
        Ok(repo) => repo,
        Err(error) => {
            tracing::warn!(
                project_id,
                ?error,
                "session-git: could not resolve the repository"
            );
            return Json(
                deny_with(&format!(
                    "{} goes through the queue, and {project_id}'s repository could not be resolved",
                    op.kind()
                ))
                .into(),
            );
        }
    };
    if !asks_for_base(command)
        && let Some(reason) = needless_sync(state, &project_id, &root, &op, deadline).await
    {
        return Json(deny_with(&reason).into());
    }

    match crate::execution::vcs::submit(
        &state.pool,
        &repo,
        &op,
        crate::execution::vcs::Origin::Shell,
    )
    .await
    {
        Ok(id) => {
            let wait = settle_wait.min(SESSION_DECISION_BUDGET.saturating_sub(started.elapsed()));
            let ticket = match crate::execution::vcs::wait_for(&state.pool, id, wait).await {
                Ok(ticket) => ticket,
                Err(error) => {
                    tracing::warn!(id, ?error, "session-git: could not read the request back");
                    crate::execution::vcs::Ticket {
                        id,
                        status: "queued".into(),
                        result_sha: None,
                        failure_reason: None,
                    }
                }
            };
            let settled =
                crate::execution::vcs::TERMINAL_STATUSES.contains(&ticket.status.as_str());
            // Only an escalated request can have a resolver run working on it; read it so the
            // sentence does not claim a person has it while a run is already resolving it.
            let resolver_run = if ticket.status == "escalated" {
                sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT resolution_run_id FROM vcs_requests WHERE id = ?",
                )
                .bind(id)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten()
                .flatten()
            } else {
                None
            };
            Json(SessionGitDecision {
                decision: "deny".to_owned(),
                reason: session_git_reason_with(id, op.kind(), &ticket, settled, resolver_run),
                request_id: Some(id),
                settled: Some(settled),
            })
        }
        Err(error) => {
            tracing::error!(?error, "session-git: could not admit the request");
            Json(
                deny_with(&format!(
                    "{} goes through the queue, and admitting it failed",
                    op.kind()
                ))
                .into(),
            )
        }
    }
}

/// What the session is told about a request it caused, by where the request stands. Pure, so every
/// outcome can be asserted without a queue. The sentence always opens the same way, and never names
/// a route the session cannot read: an editor session holds no control token.
#[cfg(test)]
pub(super) fn session_git_reason(
    id: i64,
    kind: &str,
    ticket: &crate::execution::vcs::Ticket,
    settled: bool,
) -> String {
    session_git_reason_with(id, kind, ticket, settled, None)
}

/// `session_git_reason` for a caller that knows the request's `resolution_run_id`: an escalated
/// request with a resolver run is being resolved by that run, not waiting on a person.
pub(super) fn session_git_reason_with(
    id: i64,
    kind: &str,
    ticket: &crate::execution::vcs::Ticket,
    settled: bool,
    resolver_run: Option<i64>,
) -> String {
    let head = format!("queued as vcs request #{id} ({kind}) — ");
    let why = ticket
        .failure_reason
        .as_deref()
        .unwrap_or("no reason recorded");
    let tail = match ticket.status.as_str() {
        "succeeded" => format!(
            "the queue performed it: landed at {}. Do not run it again; your worktree may have \
             moved under you, so re-read `git status`/`git log` before going on.",
            ticket.result_sha.as_deref().unwrap_or("an unrecorded sha")
        ),
        "escalated" => match resolver_run {
            Some(run) => format!(
                "it hit a conflict; resolver run {run} is resolving it. Do not retry it or \
                 resolve it by hand; the resolution arrives as a new request."
            ),
            None => "it hit a conflict and was escalated to a person. Do not retry it or \
                     resolve it by hand; the resolution arrives as a new request."
                .to_owned(),
        },
        // A session's rebase always names the branch its own worktree has checked out. Unless the
        // project granted `rebase-own-worktree` (and the worktree is clean) the executor never
        // rewrites a checked-out branch, so this blocks: retrying the same command cannot help
        // until that changes, and the advice that can is the merge the queue does perform.
        "blocked" if kind == "rebase" => format!(
            "the queue refused to start it: {why}. Nothing was changed. Retrying the same rebase \
             cannot succeed until that changes: by default the queue does not rewrite a branch a \
             worktree has checked out, and this command always names yours. Bring the base in with \
             `git merge --no-ff <onto>` (queued, from the same worktree; on a `fix/` or `spec/` \
             branch prefix it with `{NEEDS_BASE}`, or a clean sync with the integration branch is \
             refused as unnecessary), ask for the rebase from \
             a worktree that does not hold the branch, or have the owner grant \
             `rebase-own-worktree` in the project's git permissions."
        ),
        "blocked" => format!(
            "the queue refused to start it: {why}. Nothing was changed. Clear what that names, \
             then run the same command again to queue it anew."
        ),
        status @ ("failed" | "interrupted") => {
            format!("it {status}: {why}. Check the repository state before asking again.")
        }
        "rejected" if ticket.failure_reason.as_deref() == Some(crate::execution::vcs::OWNER_REFUSED_REASON) => {
            "the owner refused the change it makes to the test map, and nothing was performed.              Do not run it again."
                .to_owned()
        }
        status @ ("cancelled" | "rejected") => format!(
            "it was {status} and nothing was performed. Run the command again only if you still \
             want it."
        ),
        "awaiting_owner" => "it changes the test map, so it is held until the owner approves \
                             it. Do not run it again; the owner's decision is the next step."
            .to_owned(),
        "awaiting_gate" => format!(
            "the push is parked: {why}. The daemon pushes it by itself once the gate is green; do \
             not run it again."
        ),
        status => {
            debug_assert!(
                !settled,
                "a settled status the reason does not know: {status}"
            );
            format!(
                "still {status} after the wait. The queue will perform it; do not run it again and \
                 do not run it another way. You will be told how it ended on a later action of \
                 this session."
            )
        }
    };
    format!("{head}{tail}")
}

/// The one call this hook puts to the judge, built once from what the hook already holds.
/// Owned, because an observation outlives the request that started it.
pub(super) fn judge_asked(
    run_id: i64,
    shadow_decision_id: Option<i64>,
    project_id: Option<&str>,
    cwd: &str,
    payload: &PreToolUsePayload,
    classification: &classifier::Classification,
) -> crate::judge::Asked {
    crate::judge::Asked {
        run_id,
        shadow_decision_id,
        project_id: project_id.map(str::to_owned),
        tool_name: payload.tool_name.clone(),
        tool_input: payload.tool_input.clone(),
        cwd: cwd.to_owned(),
        action_class: classification.action_class,
        classifier_decision: classification.decision.decision.clone(),
    }
}

#[cfg(test)]
mod escalated_wording_tests {
    use super::*;

    fn escalated() -> crate::execution::vcs::Ticket {
        crate::execution::vcs::Ticket {
            id: 7,
            status: "escalated".into(),
            result_sha: None,
            failure_reason: None,
        }
    }

    #[test]
    fn escalated_with_a_resolver_run_names_the_run() {
        let text = session_git_reason_with(7, "merge", &escalated(), true, Some(6607));
        assert!(text.contains("resolver run 6607 is resolving it"), "{text}");
        assert!(!text.contains("a person"), "{text}");
    }

    #[test]
    fn escalated_without_a_resolver_run_keeps_the_person_wording() {
        let text = session_git_reason_with(7, "merge", &escalated(), true, None);
        assert!(text.contains("escalated to a person"), "{text}");
        assert_eq!(text, session_git_reason(7, "merge", &escalated(), true));
    }
}
