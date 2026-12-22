//! The loop that drives jobs: `advance`, the council before review, starting items and the tick.

use super::*;

/// How long a job nobody asked for may live, counting every minute except those spent on a pure
/// capacity wait (`CAPACITY_WAITS`), so parking on another reason cannot dodge the ceiling.
pub const MAX_JOB_LIFETIME: chrono::Duration = chrono::Duration::hours(4);

/// How long a job the owner asked for and funded may live. Its real bound is its allowance; this is
/// the backstop for a job that idles without spending. A job with no allowance keeps the four hours.
pub const COMMISSIONED_JOB_LIFETIME: chrono::Duration = chrono::Duration::hours(12);

/// How long a live job may have no worktree on record before a pass calls it broken.
///
/// `start` writes the row live before `git worktree add` finishes, and that can take minutes on a large
/// repository; past the grace the start is gone and the job is failed, which frees its slot.
pub(super) const PROVISIONING_GRACE: chrono::Duration = chrono::Duration::minutes(10);

/// PURE: whether a job with no worktree on record may still be inside `start`. An unreadable
/// `created_at` answers `false`.
pub(super) fn still_provisioning(created_at: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(created_at)
        .map(|created| now.signed_duration_since(created.with_timezone(&Utc)) <= PROVISIONING_GRACE)
        .unwrap_or(false)
}

/// How many moves one pass will make for a single job. A pass stops once it starts a node, so only
/// run-free steps chain (a gate and the finish after it); the bound is a backstop against a loop.
pub(super) const MAX_STEPS_PER_PASS: usize = 4;

/// What a node that cannot get a worktree slot means for the job: with nothing started the job cannot
/// move and parks; with an item already running the batch simply comes out smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoRoom {
    Park,
    ShrinkTheBatch,
}

/// Whether a job can move again in the same pass.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pass {
    /// A move was made that costs no run; the next one can follow immediately.
    Continued,
    /// Nothing more happens until a node lands, a brake lifts, or somebody looks at it.
    Stopped,
}

/// What the reason column says while a job is waiting on a council. One word, because `park` compares
/// it with the reason the pass started with to decide whether the feed hears of it again.
pub(super) const WAIT_COUNCIL: &str = "council";

/// What the reason column says while a job's next checkout is refused for want of disk. Unlike a held
/// slot it clears only when somebody frees space; the next pass asks the disk again.
pub(super) const WAIT_DISK: &str = "disk";

/// What the council has to say before a job's review node starts.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum BeforeReview {
    /// Start the node. `council_file` is whether a synthesis is sitting beside the queue for it.
    Go { council_file: bool },
    /// A council is deliberating. The job parks and the next tick asks again.
    Deliberating,
}

/// The question the council is asked on a job's behalf.
pub(super) fn council_review_question(task: &str) -> String {
    format!(
        "An autonomous coding job was asked to do the task below and has finished it. A reviewer is \
         about to read the resulting diff. You cannot see that diff, the repository or the queue — \
         answer from the task alone, and do not pretend otherwise.\n\n\
         Say where a change satisfying this task is most likely to have gone wrong: the mistake that \
         still passes a test suite, the requirement that gets read as done when it was only \
         started, and the thing a diff of this shape usually leaves out. Be specific to this task, \
         not to software in general.\n\n\
         The task:\n\n{task}"
    )
}

/// Puts the council in front of a job's review node, when the owner asked for one.
///
/// The council ADVISES the reviewer, it does not replace it: a synthesis may sit in the artifacts
/// directory when the node starts. Every failure walks the job on unadvised (`Go { council_file:
/// false }`) rather than holding it; only a council still deliberating parks the job.
pub(super) async fn council_before_review(
    state: &AppState,
    job: &JobRow,
    artifacts: &str,
) -> BeforeReview {
    let pool = &state.pool;
    let unadvised = BeforeReview::Go {
        council_file: false,
    };

    let existing: Option<String> = match sqlx::query_scalar::<_, Option<String>>(
        "SELECT review_council_id FROM jobs WHERE id = ?",
    )
    .bind(job.id)
    .fetch_optional(pool)
    .await
    {
        Ok(value) => value.flatten(),
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not read a job's review council");
            return unadvised;
        }
    };

    let Some(council_id) = existing else {
        // Asked of the runtime and not of the row: no roster at all and a roster that did not ask
        // for this answer the same way, which is the shipped state and must stay a silent no-op.
        if !state.council.advises_job_review() {
            return unadvised;
        }
        let question = council_review_question(job.prompt.as_deref().unwrap_or_default());
        let council_id = match crate::council::start(state, &question, None).await {
            Ok(id) => id,
            // Unreachable while `advises_job_review` implies a roster, and answered silently anyway:
            // "there is no council" is not an error a job has done anything about.
            Err(crate::council::StartError::NotConfigured) => return unadvised,
            Err(error) => {
                tracing::warn!(job_id = job.id, %error, "a job's review council would not start");
                return unadvised;
            }
        };
        // Written before the job parks, and a failed write walks the job on. The council is running
        // either way — that money is spent — but a job that parked without recording the id would
        // convene a SECOND council on its next tick and park on that one too, which is the failure
        // this order exists to make impossible.
        if let Err(error) = sqlx::query("UPDATE jobs SET review_council_id = ? WHERE id = ?")
            .bind(&council_id)
            .bind(job.id)
            .execute(pool)
            .await
        {
            tracing::warn!(
                job_id = job.id,
                council_id,
                %error,
                "a job's review council started and could not be recorded; reviewing unadvised"
            );
            return unadvised;
        }
        return BeforeReview::Deliberating;
    };

    let row = match crate::council::get_council_row(pool, &council_id).await {
        Ok(Some(row)) => row,
        // The council is gone: pruned past its ninety days, or deleted. There is nothing to wait
        // for and nothing to read, so this is the "council that failed" case by another door.
        Ok(None) => {
            tracing::warn!(
                job_id = job.id,
                council_id,
                "a job's review council is no longer on record; reviewing unadvised"
            );
            return unadvised;
        }
        Err(error) => {
            tracing::warn!(job_id = job.id, council_id, %error, "could not read a job's review council");
            return unadvised;
        }
    };
    if !row.is_settled() {
        return BeforeReview::Deliberating;
    }

    // The column is deliberately NOT cleared here. See `0137_job_review_council.sql`: `advance`
    // reaches this arm on every tick until the node actually starts, and a review that parks for a
    // worktree slot would come back to a NULL column and convene a second council. Rewriting the
    // same file on a retry is idempotent; paying for a second deliberation is not.
    let Some(synthesis) = crate::council::synthesis_of(pool, &row).await else {
        // Terminal with no synthesis: `error`, `cancelled`, or a chairman whose transcript was
        // pruned. Nothing to say, and saying nothing must not stop the review.
        return unadvised;
    };

    // Through the symlink-safe read, granted the worktree (the artifacts directory's parent): a link
    // planted at `.nucleos` or at `council.md` lands nowhere outside the tree.
    let directory = std::path::Path::new(artifacts);
    let path = directory.join(COUNCIL_FILE);
    let grant = directory.parent().unwrap_or(directory);
    if let Err(error) = crate::sandbox::artifacts::write_in(&path, grant, synthesis.as_bytes()) {
        tracing::warn!(
            job_id = job.id,
            council_id,
            %error,
            "could not write a job's council synthesis; reviewing unadvised"
        );
        return unadvised;
    }
    BeforeReview::Go { council_file: true }
}

/// The workflow walker answers beside the legacy decision on every pass, and a disagreement is
/// said, never acted on. Only the legacy road (`WALKER_DRIVES == false`) runs it: once the walker
/// is the authority there is nothing left to compare it with.
const WALKER_SHADOW: bool = true;

/// Asks `engine::decide` what the walker would do and compares it with the legacy `Next`. Changes
/// nothing: a walker that cannot answer is logged, a disagreement is said once per (job, round,
/// pair of answers). `Stuck` has no legacy word and is always a disagreement.
pub(super) async fn shadow_differential(state: &AppState, job: &JobRow, round: i64, legacy: &Next) {
    let (step, graph) = match engine::decide(state, job).await {
        Ok((step, _facts, graph)) => (step, graph),
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "the workflow walker could not answer");
            return;
        }
    };
    let walker = bridge::step_as_next(&step, &graph.graph);
    if walker.as_ref() == Some(legacy) {
        return;
    }
    tracing::warn!(
        job_id = job.id,
        ?step,
        ?legacy,
        "the workflow walker diverged from the driver"
    );
    say_once(
        &state.pool,
        job,
        "job_walker_diverged",
        &format!(
            "job {} round {}: the workflow walker answered {step:?} where the driver answered {legacy:?}",
            job.id,
            round + 1
        ),
    )
    .await;
}

/// Whether the workflow walker is the authority: `engine::decide` answers what a job does next, for
/// every job (a NULL snapshot is the embedded autopilot). `false` selects the legacy `next_step` driver.
const WALKER_DRIVES: bool = true;

/// Performs one move for a job.
pub(super) async fn advance(state: &AppState, job: &JobRow, now: DateTime<Utc>) -> Pass {
    advance_with(state, job, now, WALKER_DRIVES).await
}

/// [`advance`] with the authority chosen by the caller, so a test can run both drivers on one state.
pub(super) async fn advance_with(
    state: &AppState,
    job: &JobRow,
    now: DateTime<Utc>,
    walker_drives: bool,
) -> Pass {
    let pool = &state.pool;
    let view = match load_view(pool, job.id).await {
        Ok(view) => view,
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not read a job");
            return Pass::Stopped;
        }
    };
    if walker_drives {
        return advance_by_walker(state, job, now, &view).await;
    }

    let next = next_step(&view);
    if WALKER_SHADOW {
        shadow_differential(state, job, view.rounds.round, &next).await;
    }
    if matches!(next, Next::Wait) {
        return Pass::Stopped;
    }
    say_the_skip(pool, job, &view).await;
    if let Next::Finish(outcome) = &next {
        return finish_the_job(pool, job, *outcome, view.items.len()).await;
    }
    // The gate is a subprocess, not a run, so it passes the brakes: refusing to measure an item would
    // leave the tree holding unverified edits.
    if let Next::RunGate { ordinal } = &next {
        return gate_item(state, job, *ordinal, view.items.len()).await;
    }
    // A merge is a subprocess too, and it goes past the brakes for the same reason plus one of its
    // own: the item's work is already done and paid for, sitting on a branch. Refusing to bring it
    // in because the owner sat down would leave it there, diverging from the job's branch for as long
    // as the brake holds.
    if let Next::MergeItem { ordinal } = &next {
        return merge_item(state, job, *ordinal).await;
    }
    // A git reset, no run and no quota: refusing it under a brake would leave the job's branch
    // holding work a gate rejected for as long as the brake holds.
    if let Next::SettleRevert { ordinal } = &next {
        return settle_revert(state, job, *ordinal, None).await;
    }
    // Past the brakes with the other two, and it is the cheapest of the three: one UPDATE, no
    // subprocess and no run. Parking a job rather than writing it would leave the item reading
    // `pending` — work a person is told is still coming — for as long as the brake holds.
    if let Next::Orphan { ordinal } = &next {
        return orphan_item(pool, job, *ordinal).await;
    }

    if let Some(pass) = hold_for_brakes(state, job, &view, now).await {
        return pass;
    }
    let worktree = match resolve_worktree(state, job, now).await {
        Ok(worktree) => worktree,
        Err(pass) => return pass,
    };
    let artifacts = artifacts_for(&worktree.0);

    match next {
        Next::SpawnSpec => spawn_autopilot_node(state, job, &view, "spec", worktree, false).await,
        Next::SpawnPlan => spawn_autopilot_node(state, job, &view, "plan", worktree, false).await,
        Next::SpawnImplement(ordinals) => {
            spawn_items(state, job, &view, &artifacts, worktree, ordinals).await
        }
        Next::SpawnReview => {
            // In front of the node rather than inside `next_step`, which stays pure: this reads
            // the database, starts a council and writes a file, and none of those belong in a
            // function whose whole value is that it can be tested with a struct literal.
            match engine::before_review(state, job, &view, &artifacts).await {
                Ok(council_file) => {
                    spawn_autopilot_node(state, job, &view, "review", worktree, council_file).await
                }
                Err(pass) => pass,
            }
        }
        Next::SpawnReplan => {
            spawn_autopilot_node(state, job, &view, "replan", worktree, false).await
        }
        // All five are answered above, before the brakes; reaching one here is a dispatch bug.
        Next::Wait
        | Next::Finish(_)
        | Next::RunGate { .. }
        | Next::MergeItem { .. }
        | Next::SettleRevert { .. }
        | Next::Orphan { .. } => Pass::Stopped,
    }
}

/// The walker's pass: `engine::decide` names the step, `action_of` turns it into what the driver
/// does. Waiting, finishing, fan-boundary work, command nodes and a stuck graph cost no run and go
/// BEFORE the brakes; starting an agent node, a fan instance or a replan goes after them.
async fn advance_by_walker(
    state: &AppState,
    job: &JobRow,
    now: DateTime<Utc>,
    view: &JobView,
) -> Pass {
    let pool = &state.pool;
    // A job with no worktree on record has no facts to read and so no walk to take: all it can do
    // is start its first node, which is a run, so the brakes answer first exactly as they do on
    // the legacy road (where they stand ahead of `resolve_worktree`). Without this a braked job
    // that is still being provisioned would sit `running` instead of parking or stopping.
    if matches!(job_worktree(pool, job.id).await, Ok(None))
        && let Some(pass) = hold_for_brakes(state, job, view, now).await
    {
        return pass;
    }
    // The facts the walker reads live in the worktree, so it is resolved before the decision.
    let worktree = match resolve_worktree(state, job, now).await {
        Ok(worktree) => worktree,
        Err(pass) => return pass,
    };
    let (step, facts, graph) = match engine::decide(state, job).await {
        Ok(answer) => answer,
        Err(error @ engine::DecideError::Emission(_)) => {
            // A finished node's file will read the same on every tick, so waiting would only hold
            // the job's slot until its lifetime ceiling: it ends, with the file named in the feed.
            tracing::warn!(job_id = job.id, %error, "a node's emission is unusable; stopping the job");
            let _ = finish(pool, job.id, Outcome::Stopped).await;
            say(
                pool,
                job,
                "job_graph_unreadable",
                &format!(
                    "job {} stopped: it cannot read what its workflow needs: {error}",
                    job.id
                ),
            )
            .await;
            return Pass::Stopped;
        }
        Err(error) => {
            // Not a guess at "nothing published": the job waits, and the feed says why once.
            tracing::warn!(job_id = job.id, %error, "the workflow walker could not answer");
            say_once(
                pool,
                job,
                "job_graph_unreadable",
                &format!(
                    "job {} cannot read what its workflow needs: {error}",
                    job.id
                ),
            )
            .await;
            return Pass::Stopped;
        }
    };
    let action = engine::action_of(&step, &graph.graph);
    if matches!(action, engine::Action::Wait) {
        return Pass::Stopped;
    }
    // Said ahead of both roads a closing round can take — the ending and the replan past the
    // brakes — because the skip is the reason for either.
    say_the_skip(pool, job, view).await;

    let past_the_brakes = matches!(
        action,
        engine::Action::DispatchAgent { .. }
            | engine::Action::FanOut { .. }
            | engine::Action::Replan { .. }
    );
    if past_the_brakes && let Some(pass) = hold_for_brakes(state, job, view, now).await {
        return pass;
    }

    match action {
        engine::Action::Wait => Pass::Stopped,
        engine::Action::Finish(outcome) => {
            finish_the_job(pool, job, outcome, view.items.len()).await
        }
        engine::Action::GateErrored { .. } => {
            finish_the_job(pool, job, Outcome::GateErrored, view.items.len()).await
        }
        engine::Action::Stuck { node, key } => {
            let reason = if key == "kind" {
                format!(
                    "job {} stopped at node {node}: it is not something a job can run",
                    job.id
                )
            } else {
                // `key` is `<emitting node>.<name>`: whether that node wrote a file at all is the
                // difference between a node that did nothing and one that left a key out.
                let emitter = key.split('.').next().unwrap_or_default();
                let cause = if facts.has_emitted(emitter) {
                    format!("{emitter} wrote a file without it")
                } else {
                    format!("{emitter} wrote no file")
                };
                format!(
                    "job {} stopped at node {node}: nobody published `{key}` ({cause})",
                    job.id
                )
            };
            let _ = finish(pool, job.id, Outcome::Stopped).await;
            say(pool, job, "job_graph_stuck", &reason).await;
            Pass::Stopped
        }
        engine::Action::FanBoundary(op) => match op {
            engine::FanOp::MergeItem { item, .. } => merge_item(state, job, item).await,
            engine::FanOp::SettleRevert {
                item: Some(item), ..
            } => settle_revert(state, job, item, None).await,
            engine::FanOp::SettleRevert {
                node_id,
                item: None,
            } => {
                // No state the loader writes reads as `RevertOwed`, so this is not reachable today.
                tracing::warn!(
                    job_id = job.id,
                    node_id,
                    "a singleton revert is owed and nothing settles it"
                );
                Pass::Stopped
            }
            engine::FanOp::Orphan { item, .. } => orphan_item(pool, job, item).await,
        },
        engine::Action::DispatchCommand {
            ordinal: Some(ordinal),
            ..
        } => gate_item(state, job, ordinal, view.items.len()).await,
        engine::Action::DispatchCommand {
            node_id,
            ordinal: None,
        } => run_singleton_command(state, job, &graph, &node_id, &worktree.0).await,
        engine::Action::DispatchAgent { node_id, .. } => {
            engine::dispatch_agent_node(
                state,
                job,
                engine::AgentTarget {
                    view,
                    facts: &facts,
                    graph: &graph,
                    node_id: &node_id,
                    replan: false,
                },
                worktree,
            )
            .await
        }
        // A return edge into any node but the autopilot's `plan` is a plain loop: open the next
        // round and let the walker walk back to that node, which then runs with its own protocol
        // and its own emission cleared. Only `plan` has replan semantics (the replan prompt,
        // `runs.stage = "replan"`, the plan.json queue and its ingestion).
        engine::Action::Replan { node_id } if node_id != "plan" => {
            open_a_plain_round(pool, job).await
        }
        engine::Action::Replan { node_id } => {
            engine::dispatch_agent_node(
                state,
                job,
                engine::AgentTarget {
                    view,
                    facts: &facts,
                    graph: &graph,
                    node_id: &node_id,
                    replan: true,
                },
                worktree,
            )
            .await
        }
        engine::Action::FanOut { items, .. } => {
            let artifacts = artifacts_for(&worktree.0);
            spawn_items(state, job, view, &artifacts, worktree, items).await
        }
    }
}

/// A singleton command node: runs it, and lets the row it wrote carry the verdict to the next pass
/// (the walker reads `passed`, `failed` and `gate_errored` off it and follows the edges itself). A
/// failure with no verdict edge is the only one worth a line of its own here.
async fn run_singleton_command(
    state: &AppState,
    job: &JobRow,
    graph: &crate::workflows::effective::EffectiveGraph,
    node_id: &str,
    worktree: &Path,
) -> Pass {
    let Some(node) = graph.graph.nodes.iter().find(|node| node.id == node_id) else {
        tracing::warn!(
            job_id = job.id,
            node_id,
            "asked to run a command node the graph lacks"
        );
        return Pass::Stopped;
    };
    let instance = command_node::InstanceRef {
        round: job.round,
        ordinal: None,
    };
    let result = command_node::run_command_node(state, job, node, &instance, worktree).await;
    let gate = crate::workflows::graph::is_gate(&graph.graph.edges, node_id);
    match command_node::follow_for(&result, gate) {
        command_node::CommandFollow::Parked => Pass::Stopped,
        command_node::CommandFollow::JobFails(detail) => {
            say(
                &state.pool,
                job,
                "job_node_failed",
                &format!("job {} node {node_id} failed: {detail}", job.id),
            )
            .await;
            Pass::Continued
        }
        command_node::CommandFollow::Pass
        | command_node::CommandFollow::Fail
        | command_node::CommandFollow::GateErrored => Pass::Continued,
    }
}

/// Said ahead of both roads a closing round can take — the ending and the replan past the brakes —
/// because the skip is the reason for either, and a reader who finds a round with no review in the
/// feed should find why beside it.
async fn say_the_skip(pool: &SqlitePool, job: &JobRow, view: &JobView) {
    if the_skip_decided(view) {
        say_once(
            pool,
            job,
            "job_review_skipped",
            &format!(
                "job {} round {}: no item of the round passed, so there was nothing on the branch \
                 for a review to judge and none was run",
                job.id,
                view.rounds.round + 1
            ),
        )
        .await;
    }
}

/// Opens the next round of a job whose workflow loops back to a node that is not the planner. The
/// round column is the only thing a plain loop changes: every round-scoped node reads as not
/// entered in the new round, so the walker visits the loop's nodes again. Compare-and-set on the
/// round the pass started with, so a pass racing a second one opens one round, not two.
async fn open_a_plain_round(pool: &SqlitePool, job: &JobRow) -> Pass {
    let opened = sqlx::query("UPDATE jobs SET round = round + 1 WHERE id = ? AND round = ?")
        .bind(job.id)
        .bind(job.round)
        .execute(pool)
        .await;
    match opened {
        Ok(done) if done.rows_affected() == 1 => {
            say(
                pool,
                job,
                "job_replanned",
                &format!(
                    "job {} opened round {}: its workflow loops back to an earlier node",
                    job.id,
                    job.round + 2
                ),
            )
            .await;
            Pass::Continued
        }
        Ok(_) => Pass::Stopped,
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not open the next round");
            Pass::Stopped
        }
    }
}

/// Retires the job with `outcome` and says so.
async fn finish_the_job(pool: &SqlitePool, job: &JobRow, outcome: Outcome, items: usize) -> Pass {
    if let Err(error) = finish(pool, job.id, outcome).await {
        tracing::warn!(job_id = job.id, %error, "could not finish a job");
        return Pass::Stopped;
    }
    say(
        pool,
        job,
        "job_finished",
        &format!(
            "job {} finished `{}` after {} item(s)",
            job.id,
            outcome.as_status(),
            items
        ),
    )
    .await;
    Pass::Stopped
}

/// Puts down a pending item whose dependency will not land.
async fn orphan_item(pool: &SqlitePool, job: &JobRow, ordinal: usize) -> Pass {
    let marked = super::recorded::record_on(
        pool,
        super::recorded::Watch::job_nodes(job.id),
        "dependency_will_not_land",
        sqlx::query(
            "UPDATE job_nodes SET status = 'orphaned'
             WHERE job_id = ? AND ordinal = ? AND status = 'pending'",
        )
        .bind(job.id)
        .bind(ordinal as i64),
    )
    .await;
    match marked {
        // The compare-and-swap matters for the same reason `spawn_node`'s does: two passes
        // reaching this at once must not both act, and an item that stopped being `pending` in
        // between is one somebody else has already decided about.
        Ok(result) if result.rows_affected() == 1 => {
            say(
                pool,
                job,
                "job_item_orphaned",
                &format!(
                    "job {} at item {}: something it depends on will not land, so it was put down without being attempted",
                    job.id,
                    ordinal + 1
                ),
            )
            .await;
            Pass::Continued
        }
        Ok(_) => Pass::Continued,
        Err(error) => {
            tracing::warn!(job_id = job.id, ordinal, %error, "could not put down an orphaned item");
            Pass::Stopped
        }
    }
}

/// The brakes, for anything about to START a run. `None` is go; `Some` is the pass that parked or
/// stopped the job.
async fn hold_for_brakes(
    state: &AppState,
    job: &JobRow,
    view: &JobView,
    now: DateTime<Utc>,
) -> Option<Pass> {
    let pool = &state.pool;
    match brakes(state, job, now).await {
        Brake::Go => None,
        Brake::Park { reason, detail } => Some(park(state, job, reason, &detail).await),
        Brake::Stop { detail } => {
            // A batch can still have nodes in flight here; a retired job is never driven again,
            // so nothing else would stop them.
            if let Err(error) = stop_nodes_in_flight(state, job.id).await {
                tracing::warn!(job_id = job.id, %error, "could not stop a stopped job's nodes");
            }
            let _ = retire(pool, job.id, STATUS_STOPPED).await;
            say(
                pool,
                job,
                "job_stopped",
                // "Unfinished" is asked of `claimable_as` rather than spelled out as a list of
                // states, because that function is already the one place saying which states are
                // work the queue still owes a run — including `GateRetriable`, an item whose gate
                // went red with a retry left.
                &format!(
                    "job {} stopped with {} item(s) unfinished: {detail}",
                    job.id,
                    view.items
                        .iter()
                        .filter(|item| item.state.claimable_as().is_some())
                        .count()
                ),
            )
            .await;
            Some(Pass::Stopped)
        }
    }
}

/// The job's worktree, or the pass that ends this one without it.
async fn resolve_worktree(
    state: &AppState,
    job: &JobRow,
    now: DateTime<Utc>,
) -> Result<(PathBuf, String), Pass> {
    let pool = &state.pool;
    match job_worktree(pool, job.id).await {
        Ok(Some(worktree)) => Ok(worktree),
        Err(error) => {
            tracing::warn!(
                job_id = job.id,
                %error,
                "could not read a job's worktree; skipping this pass"
            );
            Err(Pass::Stopped)
        }
        Ok(None) if still_provisioning(&job.created_at, now) => Err(Pass::Stopped),
        Ok(None) => {
            let _ = finish(pool, job.id, Outcome::Failed).await;
            say(
                pool,
                job,
                "job_failed",
                &format!(
                    "job {} has no worktree on record to run its nodes in",
                    job.id
                ),
            )
            .await;
            Err(Pass::Stopped)
        }
    }
}

/// Starts one of the autopilot's own nodes (`spec`, `plan`, `review`, `replan`) with its
/// hard-coded prompt and no launcher: the legacy road.
async fn spawn_autopilot_node(
    state: &AppState,
    job: &JobRow,
    view: &JobView,
    stage: &str,
    worktree: (PathBuf, String),
    council_file: bool,
) -> Pass {
    let Some(prompt) =
        engine::autopilot_protocol(state, job, view, stage, &worktree.0, council_file).await
    else {
        return Pass::Stopped;
    };
    spawn_node(
        state,
        job,
        NodeSpec {
            node_id: stage,
            claim: None,
            launch: super::dispatch::NodeLaunch::plain(prompt),
        },
        worktree,
        NoRoom::Park,
    )
    .await
}

/// One node per ordinal, in order, under the ONE brake reading this pass took. A brake is a
/// statement about the JOB — its budget, the owner's attention, the window — so re-reading it
/// between two items of one batch would let the second half be refused under a rule the first half
/// was allowed under, for the same job at the same moment.
async fn spawn_items(
    state: &AppState,
    job: &JobRow,
    view: &JobView,
    artifacts: &str,
    worktree: (PathBuf, String),
    ordinals: Vec<usize>,
) -> Pass {
    let pool = &state.pool;
    let mut step = Pass::Stopped;
    for (position, ordinal) in ordinals.into_iter().enumerate() {
        // Re-read between items for the reason `drive` re-reads between passes: the item
        // before this one may have parked the job for want of a slot, or ended it because
        // its run could not be created at all, and the next item must not be started on top
        // of either. `is_paused` as well as the live list, because `waiting` IS live.
        if position > 0 {
            let Ok(current) = load_job(pool, job.id).await else {
                break;
            };
            if !LIVE_STATUSES.contains(&current.status.as_str()) || is_paused(&current.status) {
                break;
            }
        }
        step = start_item(
            state,
            job,
            view,
            artifacts,
            worktree.clone(),
            ordinal,
            // The first item parks the job when the project has no room, and the ones after
            // it do not. With something already started the job is not blocked; it is at the
            // project's ceiling, and `waiting` would be a status the next tick has to undo.
            if position == 0 {
                NoRoom::Park
            } else {
                NoRoom::ShrinkTheBatch
            },
        )
        .await;
    }
    step
}

/// The items a replan needs told about: the ones that broke (`gate_failed` and `failed`), by ordinal.
/// `skipped` is a proposal for a person and `gate_errored` ends the job, so neither is listed. A read
/// that fails answers an empty list: the round about to open is worth more than the context.
pub(super) async fn unfinished_items(pool: &SqlitePool, job_id: i64) -> Vec<Unfinished> {
    sqlx::query_as::<_, (i64, String, Option<String>)>(
        "SELECT ordinal, description, gate_output FROM job_nodes
         WHERE job_id = ? AND ordinal IS NOT NULL AND status IN ('gate_failed', 'failed')
         ORDER BY ordinal",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(ordinal, description, gate_output)| Unfinished {
        ordinal: ordinal as usize,
        description,
        gate_output,
    })
    .collect()
}

/// Starts one item's node: the whole of what the batch loop does for one ordinal.
pub(super) async fn start_item(
    state: &AppState,
    job: &JobRow,
    view: &JobView,
    artifacts: &str,
    worktree: (PathBuf, String),
    ordinal: usize,
    no_room: NoRoom,
) -> Pass {
    let pool = &state.pool;
    // What the claim below has to find. Taken from the verdict this pass already reached —
    // `next_step` named this ordinal precisely because `item_state_from` called it `Pending`
    // or `GateRetriable` — rather than asked of the database a second time, so the retriable rule lives in one place.
    let Some(held) = view
        .items
        .get(ordinal)
        .and_then(|item| item.state.claimable_as())
    else {
        tracing::warn!(
            job_id = job.id,
            ordinal,
            "asked to implement an item that is not startable"
        );
        return Pass::Stopped;
    };
    let row = sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<String>)>(
        "SELECT description, files, gate_output, agent_id FROM job_nodes
             WHERE job_id = ? AND ordinal = ?",
    )
    .bind(job.id)
    .bind(ordinal as i64)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    // `gate_output` is NULL for every item on its first attempt, which is every item of every
    // job that never retries anything — so the `None` this reads is the prompt staying
    // exactly as it was, not a fallback.
    let Some((description, files, gate_output, agent_id)) = row else {
        tracing::warn!(job_id = job.id, ordinal, "a job item lost its description");
        return Pass::Stopped;
    };
    // A hint that will not parse is no hint. It is an optimisation for where to start
    // reading, and refusing to run the item over it would fail the work for the sake of the
    // advice about the work.
    let files: Vec<String> = files
        .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
        .unwrap_or_default();
    let persona = persona_for(pool, agent_id.as_deref()).await;
    let prompt = implement_prompt(
        &description,
        ordinal,
        view.items.len(),
        artifacts,
        &files,
        gate_output.as_deref(),
        persona.as_deref(),
    );
    spawn_node(
        state,
        job,
        NodeSpec {
            node_id: "implement",
            claim: Some(ItemClaim { ordinal, held }),
            launch: super::dispatch::NodeLaunch::plain(prompt),
        },
        worktree,
        no_room,
    )
    .await
}

/// Drives one job as far as it will go this pass.
pub(super) async fn drive(state: &AppState, job: JobRow, now: DateTime<Utc>) {
    let pool = &state.pool;

    // Bookkeeping about work that already happened, before any decision and before any brake.
    match reconcile_nodes_at(state, &job, now).await {
        Ok(Reconciled::KeepGoing) => {
            // The bundle's own agent nodes land beside the autopilot's, on both roads: `drive` is
            // what `advance` runs under.
            if let Err(error) = landing::land_nodes(state, &job).await {
                tracing::warn!(job_id = job.id, %error, "could not land a job's agent nodes");
                return;
            }
        }
        // Already retired, and with a line in the feed saying why. Carrying on would drive a job
        // that has ended — and, in the one case that returns this, would advance the queue onto a
        // tree that could not be put back.
        Ok(Reconciled::JobRetired) => return,
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not reconcile a job's nodes");
            return;
        }
    }

    // Checked before anything is started and while parked. Time parked on a capacity wait (no slot,
    // no disk, an excluded partner) does not count: the job did nothing but wait for room.
    let ceiling = lifetime_ceiling(&job);
    let waited = capacity_waited(pool, job.id, now).await;
    if let Ok(started) = DateTime::parse_from_rfc3339(&job.created_at)
        && now.signed_duration_since(started.with_timezone(&Utc)) - waited > ceiling
    {
        // The node in flight goes first, as a cancel's does: the job is never driven again once
        // it is retired, so a node left running would work on with nobody to stop it.
        if let Err(error) = stop_nodes_in_flight(state, job.id).await {
            tracing::warn!(job_id = job.id, %error, "could not stop an expired job's nodes");
        }
        let _ = retire(pool, job.id, STATUS_EXPIRED).await;
        say(
            pool,
            &job,
            "job_expired",
            &format!(
                "job {} passed the {}-hour ceiling and stopped; what it finished is on its branch",
                job.id,
                ceiling.num_hours()
            ),
        )
        .await;
        return;
    }

    // Unparked before the brakes are read, never by the brake that lifted: the job does not have to
    // remember which one stopped it, and whatever is still on parks it again below.
    if is_paused(&job.status) && resume(pool, job.id).await.is_err() {
        return;
    }

    // Said on the job itself, not left to be inferred from the approval queue. Until this, the row
    // read `implementing` while the entire chain was blocked on a person, and nothing connected the
    // proposal they were looking at to the job it came from.
    match node_awaiting_approval(pool, job.id).await {
        Ok(true) => {
            let _ = pause(pool, job.id, STATUS_AWAITING_APPROVAL, "approval").await;
            return;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not read a job's paused nodes");
            return;
        }
    }

    for _ in 0..MAX_STEPS_PER_PASS {
        let Ok(current) = load_job(pool, job.id).await else {
            return;
        };
        if !LIVE_STATUSES.contains(&current.status.as_str()) {
            return;
        }
        // Carries the reason the pass STARTED with, so `park` can tell a new reason from a repeat.
        let current = JobRow {
            wait_reason: job.wait_reason.clone(),
            status: job.status.clone(),
            ..current
        };
        if advance(state, &current, now).await == Pass::Stopped {
            return;
        }
    }
}

/// One pass over every live job.
pub async fn job_tick(state: &AppState, now: DateTime<Utc>) {
    // Counted by the graceful drain: a pass in `run_gate` has no run row the drain could see.
    let _pass = crate::shutdown::JobPassGuard::enter();
    // before the kill switch, because saying a correction did not finish is not work,
    // and a notice that waits for the owner to lift the switch arrives too late.
    crate::judge::correction::report_ended_corrections(&state.pool).await;

    // The panic button stops the chain, not just the node — and it fails closed, so a switch that
    // cannot be read holds every job. It marks no job terminal: a database hiccup that retired every
    // job in flight would be a far worse failure than the one the switch is for.
    if crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
    {
        return;
    }

    // Before the pass, so a slot freed here is available to the very jobs about to be driven. Runs
    // derive their slots from liveness (no single funnel releases them), so this sweep keeps the table honest.
    // Skipped for this tick while the write path is congested: the sweep is housekeeping and the
    // next tick repeats it, whereas queueing another write behind a stall deepens it.
    if nucleos_base::write_latency::congested() {
        tracing::debug!("concurrency sweep skipped: the write path is congested");
    } else {
        match crate::execution::concurrency::reconcile_orphaned_slots(&state.pool).await {
            Ok(freed) if freed > 0 => {
                tracing::warn!("freed {freed} concurrency slot(s) whose owner was no longer live");
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "could not sweep orphaned concurrency slots"),
        }
    }

    // The interval's first tick is the startup pass, so this heals a crash between a final verdict
    // and its credit within one tick. It stays after the kill switch: an engaged switch defers the
    // work without losing it because `credited_at` remains NULL.
    match crate::brief::sweep(&state.pool).await {
        Ok(0) => {}
        Ok(credited) => tracing::debug!(credited, "credited briefings whose verdict is final"),
        Err(error) => tracing::warn!(%error, "could not sweep uncredited briefings"),
    }

    // Before the jobs are driven, because the measurement is about the state the trees are in NOW
    // and driving a job changes them. It carries a deadline of its own: a `git status` over a large
    // tree is what this pass costs, and nothing here may delay the work the tick exists to do.
    crate::execution::collision::measure(&state.pool).await;

    let jobs = match live_jobs(&state.pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "could not load live jobs");
            return;
        }
    };
    for job in jobs {
        reclaim_the_slot(state, &job).await;
        drive(state, job, now).await;
    }
}

/// Puts a live job back on a slot it should never have been off: a daemon that died between `start`'s
/// insert and its claim leaves a live job holding nothing, and the sweep cannot heal that.
/// `claim` is idempotent per owner. A full house is only logged: this job already runs.
pub(super) async fn reclaim_the_slot(state: &AppState, job: &JobRow) {
    let owner = crate::execution::worktree::Owner::Job(job.id);
    match crate::execution::concurrency::claim(&state.pool, &job.project_id, owner).await {
        Ok(crate::execution::concurrency::ClaimOutcome::Claimed(_)) => {}
        Ok(crate::execution::concurrency::ClaimOutcome::Full(full)) => tracing::warn!(
            job_id = job.id,
            project_id = %job.project_id,
            reason = %full.reason(),
            "a live job holds no concurrency slot and there is no room to give it one"
        ),
        Err(error) => {
            tracing::warn!(job_id = job.id, %error, "could not confirm a live job's slot");
        }
    }
}

/// The job tick's own loop.
pub async fn run_job_loop(state: AppState) {
    let mut interval = tokio::time::interval(JOB_TICK);
    loop {
        interval.tick().await;
        let tick_state = state.clone();
        survive_panic(async move { job_tick(&tick_state, Utc::now()).await }).await;
    }
}

/// Runs one tick on its own task, so a panic inside it comes back as a logged value instead of
/// ending the loop: the loop is spawned bare, and one panic would otherwise stop all job
/// scheduling until the daemon restarted. A task is used instead of `catch_unwind` because it
/// needs no extra dependency and also covers a panic on any await point of the tick.
pub(super) async fn survive_panic<F>(tick: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    match tokio::spawn(tick).await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "a job tick panicked; the loop carries on");
            false
        }
    }
}

pub(super) const JOB_TICK: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
mod survive_panic_tests {
    use super::survive_panic;

    #[tokio::test]
    async fn a_panicking_tick_is_reported_and_the_next_one_still_runs() {
        assert!(!survive_panic(async { panic!("tick blew up") }).await);
        assert!(survive_panic(async {}).await);
    }
}
