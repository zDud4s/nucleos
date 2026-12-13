//! A run's git operation handed to the daemon's queue: the run is refused the command and told the
//! request that carries it.
//!
//! One admission for both verdicts that reach it. A call the classifier parks comes here for any
//! queueable operation. A call it allows comes here for a merge only: git's own pre-merge-commit
//! hook refuses that merge in the shell, so an `allow` would leave the run with nothing queued.

use std::path::Path;

use serde_json::Value;

use super::own_merge;
use super::*;

/// Which operations of a command line may be handed to the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Queueable {
    /// Whatever the queue has a spelling for: the call was going to ask for approval anyway.
    Any,
    /// Merges alone: the call is allowed, and nothing else about it changes.
    MergeOnly,
}

/// What the reads concluded about an operation the queue applies to.
enum Admission {
    Refuse(Decision),
    AlreadyQueued {
        request_id: i64,
        rest: &'static str,
    },
    Submit {
        repo: crate::execution::vcs::ResolvedRepo,
        op: crate::execution::vcs::Op,
        why: String,
        rest: &'static str,
    },
}

/// The `deny` that answers a call whose operation the queue takes, or `None` when it does not apply
/// and the call keeps its verdict. The caller has already established that the run is in flight and
/// that the project's rules were read.
///
/// The reads are bounded by the hook's budget, and running out of it is a `None` like any other
/// failed probe. The writes come after them, outside the bound, so none is cut half way.
pub(super) async fn queued_git_decision(
    state: &AppState,
    run_id: i64,
    project_id: Option<&str>,
    cwd: Option<&str>,
    payload: &PreToolUsePayload,
    queueable: Queueable,
    started: Instant,
) -> Option<Decision> {
    let reads = admission(state, run_id, project_id, cwd, payload, queueable);
    match hook_budget::within(started, run_id, "declared git probes", reads)
        .await
        .flatten()?
    {
        Admission::Refuse(decision) => Some(decision),
        Admission::AlreadyQueued { request_id, rest } => {
            let _ = count_denial_and_stop_a_prober(state, run_id, &payload.tool_name).await;
            Some(Decision {
                decision: "deny".to_owned(),
                reason: format!(
                    "this action is already in the daemon's git queue as request {request_id}, and \
                     will be carried out there — do not attempt it again{rest}"
                ),
            })
        }
        Admission::Submit {
            repo,
            op,
            why,
            rest,
        } => {
            let request_id = crate::execution::vcs::submit_declared(
                &state.pool,
                &repo,
                &op,
                crate::execution::vcs::Origin::Run(run_id),
            )
            .await
            .ok()?;
            Some(Decision {
                decision: "deny".to_owned(),
                reason: format!(
                    "this action was handed to the daemon's git queue as request {request_id} \
                     because {why}, and will be carried out there — do not attempt it again{rest}"
                ),
            })
        }
    }
}

/// The read-only half of [`queued_git_decision`]: safe to drop at any await.
async fn admission(
    state: &AppState,
    run_id: i64,
    project_id: Option<&str>,
    cwd: Option<&str>,
    payload: &PreToolUsePayload,
    queueable: Queueable,
) -> Option<Admission> {
    let project_id = project_id?;
    let run_cwd = cwd?;
    let command = payload.tool_input.get("command").and_then(Value::as_str)?;
    // The branch is read where the segment RUNS, not where the run stands: `cd x &&` and `git -C x`
    // move it. A directory change this reader cannot follow is not auto-queued.
    let segments = crate::execution::vcs::directed_segments(command);
    let (segment, probe) = segments.iter().find_map(|segment| {
        let op = queue_op(&segment.command, QUEUE_OP_PROBE_BRANCH)?;
        let wanted =
            queueable == Queueable::Any || matches!(op, crate::execution::vcs::Op::Merge { .. });
        wanted.then_some((segment, op))
    })?;
    // The declared list is the first I/O: a command with nothing to queue pays none.
    let declared = crate::project::policy::git_ops(&state.pool, project_id).await;
    // A project that declared nothing pays no git probe for anything but a merge: that is the only
    // shape a tree leaf may sync its own worktree with (`own_merge`).
    if declared.is_empty() && !matches!(probe, crate::execution::vcs::Op::Merge { .. }) {
        return None;
    }
    let dir = match &segment.dir {
        crate::execution::vcs::SegmentDir::Session => std::path::PathBuf::from(run_cwd),
        crate::execution::vcs::SegmentDir::Steps(steps) => {
            crate::execution::vcs::resolve_segment_dir(Path::new(run_cwd), steps)
        }
        crate::execution::vcs::SegmentDir::Unfollowable(_) => return None,
    };
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let root = crate::execution::git_exec::toplevel(&dir, deadline)
        .await
        .ok()?;
    let branch = crate::execution::git_exec::current_branch(&root, deadline)
        .await
        .ok()?;

    let worktree_project =
        crate::execution::vcs::project_for_worktree(&state.pool, &root, deadline)
            .await
            .ok()?;
    if worktree_project != project_id {
        return None;
    }
    let repo = crate::execution::vcs::resolve_repo(&state.pool, project_id)
        .await
        .ok()?;

    let op = queue_op(&segment.command, &branch)?;
    let declaration = declared.iter().find(|(kind, _)| kind == op.kind());
    // No declaration, but a tree leaf merging its tree's feature branch or the integration branch
    // into its own worktree is queued all the same.
    let leaf_sync = match (&op, declaration) {
        (crate::execution::vcs::Op::Merge { source, target }, None) => {
            own_merge::is_leaf_sync_merge(
                &state.pool,
                run_id,
                project_id,
                Path::new(run_cwd),
                &root,
                source.as_str(),
                target.as_str(),
            )
            .await
        }
        _ => false,
    };
    if declaration.is_none() && !leaf_sync {
        return None;
    }
    // The declaration is a grant. One that does not cover this requester is not a refusal: it
    // simply does not apply, and the call keeps its verdict. The push refusal below stays
    // unconditional.
    if let Some((_, permission)) = declaration
        && *permission != crate::role_policy::Permission::default()
        && !matches!(op, crate::execution::vcs::Op::Push { .. })
    {
        let caller = crate::role_policy::Caller {
            agent_id: payload.agent_id.clone(),
            agent_type: payload.agent_type.clone(),
            // A call with subagent markers but no usable `agent_id` must not resolve to the root.
            subagent: payload.subagent,
        };
        let who = crate::role_policy::resolve_requester(&state.pool, &caller, Some(run_id)).await;
        if !permission.admits(&who) {
            return None;
        }
    }
    // A run is never the owner's top-level session, so a declared push does not auto-queue: it is
    // refused and says who may push.
    if matches!(op, crate::execution::vcs::Op::Push { .. }) {
        return Some(Admission::Refuse(Decision {
            decision: "deny".to_owned(),
            reason: crate::role_policy::PUSH_REFUSAL.to_owned(),
        }));
    }

    let rest = if segments.len() > 1 {
        ". The other commands on that line did not run: run `git merge` and `git commit` as their own command, never chained with other commands"
    } else {
        ""
    };
    // A retry names the request already waiting instead of adding a second one, and spends the
    // prober allowance like any other retry of queued work. A lookup that fails queues nothing.
    if let Some(request_id) =
        crate::execution::vcs::unfinished_request_of_run(&state.pool, run_id, &op)
            .await
            .ok()?
    {
        return Some(Admission::AlreadyQueued { request_id, rest });
    }
    let why = if declaration.is_some() {
        format!("{project_id} declared {} in advance", op.kind())
    } else {
        "a tree leaf may bring its tree's base into its own worktree".to_owned()
    };
    Some(Admission::Submit {
        repo,
        op,
        why,
        rest,
    })
}
