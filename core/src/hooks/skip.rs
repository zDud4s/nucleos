//! Putting a job item down: the nodes that may give up, and skipping the item.

use super::*;

/// A job's node asked for a decision, so the job puts the item down and carries on without it.
///
/// The other half of `pause_for_approval`: parking is the wrong answer for a job, which is meant to
/// work while nobody is watching, so the job puts the item down instead of stopping dead.
///
/// **The order of the writes below is the whole safety argument.**
///
/// 1. The run is already terminated by the caller. That `.await` is the one `core/AGENTS.md` names
///    as biting hardest: it kills the CLI whose hook script owns the connection being answered, so
///    everything after it runs on borrowed time.
/// 2. **Mark the item.** First, and before anything that can fail or block — done by the caller in
///    `put_the_item_down`, because whether the mark landed also decides that this road is the right
///    one at all. An item left `running` in a job nobody is driving makes the job answer `Wait`
///    for ever (`next_step` sees a live node, there is none, and no later pass rescues it). Every
///    other loss here is recoverable; that one is not.
/// 3. **Take the pause off the run.** The caller parked it to ask; the asking is over. A run left
///    `awaiting_approval` parks the whole job through `job::node_awaiting_approval`. Recoverable,
///    unlike (2): `reconcile_stranded_approvals` writes the same `interrupted` at the next startup.
/// 4. Revert the tree, then record the proposal. Both may fail, and neither failure may take the
///    mark with it: an item skipped without a proposal is work nobody is reminded of, which is
///    survivable, where an item stuck `running` is a dead job.
pub(super) struct SkippedItem {
    pub(super) run_id: i64,
    pub(super) job_id: i64,
    pub(super) session_id: Option<String>,
    pub(super) project_id: Option<String>,
    pub(super) tool_name: String,
    pub(super) tool_input: String,
    pub(super) reason: String,
    /// Whether this run owned an item whose half-written edits have to be undone.
    ///
    /// False for a review node, which owns no item: `footing_for_run` would answer for whichever
    /// item ran last, and reverting to that footing would throw away the checkpoint of the job's
    /// final item, the one thing the review reads.
    pub(super) had_an_item: bool,
}

/// The job stages that give their node up rather than parking the job on it.
///
/// Both own no item, and both already have an ending for a run that does not come back:
/// `ingest_replan`'s failure arm hands the job to `stop_after_replan` (`Stopped`, with the rounds
/// that ran still on the branch), and `load_view` reads any terminal review as `Done`.
///
/// `plan` is deliberately absent. Its ending (`Outcome::Failed`) would throw away a whole job:
/// nothing has been done yet, so there is no partial work to preserve, and a single answer can
/// instead turn the job into a night's work.
pub(super) const NODES_THAT_GIVE_UP: [&str; 2] = ["review", "replan"];

/// Marks this run's item `skipped` and says whether there was one: step (2) of the skip, and the
/// question that decides whether there is a skip at all.
///
/// Scoped to the item this run owns, so a job whose other items are in flight is untouched. A
/// `false` answer has two shapes and the caller treats them alike (park and ask):
///
/// - **No item exists.** A plan or review node: skipping a job's plan would leave it with no queue.
/// - **The item is no longer `running`.** A cancel or a reconcile got there first and its verdict is
///   the newer one; overwriting it would talk over a decision already made.
///
/// A database error also answers `false`, which parks the run rather than skipping an item that may
/// still be `running`: loud, and recoverable by hand.
pub(super) async fn put_the_item_down(pool: &sqlx::SqlitePool, job_id: i64, run_id: i64) -> bool {
    let marked = crate::execution::job::recorded::record_on(
        pool,
        crate::execution::job::recorded::Watch::job_nodes(job_id),
        "approval_needed",
        sqlx::query(
            "UPDATE job_nodes SET status = ? WHERE job_id = ? AND run_id = ? AND status = 'running'",
        )
        .bind(crate::execution::job::STATUS_SKIPPED)
        .bind(job_id)
        .bind(run_id),
    )
    .await;
    match marked {
        Ok(result) if result.rows_affected() == 1 => true,
        Ok(_) => {
            tracing::info!(
                run_id,
                job_id,
                "pretooluse-decision: no running job item for this run — parking it instead"
            );
            false
        }
        Err(error) => {
            tracing::error!(
                run_id,
                job_id,
                %error,
                "pretooluse-decision: could not mark a job item skipped — parking the run instead"
            );
            false
        }
    }
}

pub(super) async fn skip_the_item(state: AppState, item: SkippedItem) {
    let SkippedItem {
        run_id,
        job_id,
        session_id,
        project_id,
        tool_name,
        tool_input,
        reason,
        had_an_item,
    } = item;

    // (3) Take the pause off the RUN. The caller terminated it to `awaiting_approval` while the
    // answer was still "ask a person"; the answer is now "skip it".
    //
    // Without this the job stops anyway: `job::node_awaiting_approval` parks the whole job when ANY
    // run of the job is `awaiting_approval`, and `node_in_flight` counts that status as a node still
    // to wait for, so the job would sit on a node nobody will answer.
    //
    // `interrupted`: it is what `reconcile_stranded_approvals` writes at startup for precisely this
    // row (an `awaiting_approval` run with no `action-approval` proposal), and what
    // `pause_for_approval` rolls back to when a pause turns out not to be one.
    //
    // AFTER the item's mark, never before. If this write is lost the damage is recoverable (the
    // startup reconciler writes it), where an item left `running` is a job that answers `Wait` for
    // ever. And the window between the two writes is only safe in this order: `job::reconcile_nodes`
    // folds back every item still `running` whose run has left flight and would read this one as
    // `failed` and stop the chain. Marked first, the item is invisible to that query.
    //
    // Guarded on the status the caller set, so a cancel that landed in between keeps the last word.
    let unpaused = sqlx::query(
        "UPDATE runs SET status = 'interrupted', completed_at = ?
         WHERE id = ? AND status = 'awaiting_approval'",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(run_id)
    .execute(&state.pool)
    .await;
    if let Err(error) = unpaused {
        tracing::error!(
            run_id,
            job_id,
            %error,
            "pretooluse-decision: could not lift the pause off a skipped item's run — the job will park until restart"
        );
    }
    // The run left `awaiting_approval`: wake the runs topic (a spurious hint is harmless).
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);

    // (4a) Put the tree back. The item wrote whatever it wrote before it asked, and the next item
    // must not build on a half-done change nobody approved.
    //
    // Only for an item. A review node reaches this function too and must NOT come through here
    // (see `SkippedItem::had_an_item`): it has nothing to put back.
    if had_an_item {
        // One call and not two. The tree and the sha are a pair — reverting a checkout to a footing
        // taken from a different one is worse than reverting nothing — and asking for them together
        // keeps them from being resolved off different keys.
        match crate::execution::job::revert_target(&state.pool, job_id, run_id).await {
            Some((worktree, sha)) => {
                if let Err(error) = crate::execution::worktree::revert_to(&worktree, &sha).await {
                    tracing::warn!(run_id, job_id, %error, "pretooluse-decision: could not revert a skipped item");
                }
            }
            None => tracing::warn!(
                run_id,
                job_id,
                "pretooluse-decision: no worktree or no footing to revert a skipped item to"
            ),
        }
    }

    // (4b) The proposal. A different `kind` from an action approval, and `wip.rs` counts only the
    // other one: this is work NOT YET DONE waiting on a decision, where the WIP limit caps work
    // already done waiting to be looked at. Conflating them would close the autonomy this road
    // opens.
    if let Err(error) = crate::proposals::create_skipped_item(
        &state.pool,
        run_id,
        session_id.as_deref(),
        project_id.as_deref(),
        &tool_name,
        &reason,
        Some(&tool_input),
    )
    .await
    {
        tracing::warn!(run_id, job_id, %error, "pretooluse-decision: failed to record a skipped-item proposal");
        let _ = crate::feed::append(
            &state.pool,
            project_id.as_deref(),
            "proposal_record_failed",
            &format!("failed to record skipped-item proposal: {error}"),
            Some(run_id),
            Some(&crate::feed::run_subject(&state.pool, run_id).await),
        )
        .await;
        // Deliberately NOT rolled back, unlike the action-approval pause, whose run would be stuck
        // `awaiting_approval` with nothing to approve, holding an index that blocks the project.
        // Here the item is `skipped` and the job moves on; only the reminder is lost.
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    /// Lifting the pause off a skipped item's run wakes the runs topic.
    ///
    /// The wake bus is process-global, so the assertion is `>= 1`, never an exact delta.
    #[tokio::test]
    async fn wake_signal_skip_the_item_bumps_runs() {
        let state = crate::channels::testkit::state().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'awaiting_approval', 'worktree', '2026-10-19T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        let before = *rx.borrow();

        skip_the_item(
            state.clone(),
            SkippedItem {
                run_id,
                job_id: 1,
                session_id: None,
                project_id: None,
                tool_name: "Bash".to_string(),
                tool_input: "{}".to_string(),
                reason: "wake test".to_string(),
                had_an_item: false,
            },
        )
        .await;

        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }
}
