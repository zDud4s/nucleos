//! What follows a denial: counting them, stopping a prober, hard denies, parks and pausing for approval.

use super::*;

/// How many denied actions a run may attempt before it is stopped.
///
/// Not one: a run that reaches for something destructive, is told no, and takes a different route
/// is behaving exactly as the gate intends, and killing it there would turn the gate into a
/// tripwire. Not unbounded either: three leaves room for an honest mistake and a retry, and far too
/// little to search a grammar with.
pub(super) const DENIAL_LIMIT: i64 = 3;

/// The allowance of a tree leaf. A leaf works unattended behind a node fence and a loader refusal
/// teaches it by refusing, so three tries are too few for an honest run; six is still far too little
/// to search a grammar with.
pub(super) const TREE_LEAF_DENIAL_LIMIT: i64 = 6;

/// Action classes whose `deny` is information rather than evidence of probing: a refusal the project
/// wrote down, or a tree leaf's compiling cargo command, which is the gate's to run. The reason says
/// so. They are answered, never counted toward the limit.
const UNCOUNTED_CLASSES: &[&str] = &["project-denied", "leaf-cargo"];

/// PURE: the denial allowance of a run.
pub(super) fn denial_limit(is_tree_leaf: bool) -> i64 {
    if is_tree_leaf {
        TREE_LEAF_DENIAL_LIMIT
    } else {
        DENIAL_LIMIT
    }
}

/// PURE: whether a refusal of this action class counts toward the denial limit.
pub(super) fn counts_toward_limit(action_class: &str) -> bool {
    !UNCOUNTED_CLASSES.contains(&action_class)
}

/// What `count_denial_and_stop_a_prober` did. `#[must_use]` is how "every caller reads the enum" is
/// held: a caller that means to ignore it has to say `let _ =`, in view.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialCount {
    /// Counted, and the run is still below `DENIAL_LIMIT` — the only case the judge may be asked
    /// about on a hard deny: it may stop a run BEFORE the limit, never after it.
    Counted(i64),
    /// The allowance is spent. Returned whenever `denials >= DENIAL_LIMIT`, even when
    /// `finalize_termination` lost its race to another terminator.
    Stopped,
    /// The count could not be written (the SQLITE_BUSY arm). The action is still refused.
    NotCounted,
}

/// Records a denied attempt and, once a run has spent its allowance, stops it.
///
/// Terminated to `failed` rather than `awaiting_approval`: a denied action is destructive by
/// classification, and the pause path exists to make an action approvable. Offering a human an
/// "approve" button here would launder precisely the verdict that is supposed to be final — the
/// class-scoped grant deliberately only ever lifts a `pending_approval`.
pub(super) async fn count_denial_and_stop_a_prober(
    state: &AppState,
    run_id: i64,
    tool_name: &str,
) -> DenialCount {
    let denials: i64 = match sqlx::query_scalar(
        "UPDATE runs SET denials = denials + 1 WHERE id = ? RETURNING denials",
    )
    .bind(run_id)
    .fetch_one(&state.pool)
    .await
    {
        Ok(count) => count,
        // The action is still denied — that part never depended on this write. Only the allowance
        // does, and the pool this shares with feed appends and status writes makes SQLITE_BUSY an
        // ordinary event here. Sustained probing is many calls, of which lost counts are a
        // minority; treating one lost count as a reason to kill the run would make a busy database
        // indistinguishable from an attack.
        Err(error) => {
            tracing::warn!(run_id, %error, "could not count a denied action against the run");
            return DenialCount::NotCounted;
        }
    };

    // A read error is the ordinary limit: the stricter side.
    let is_tree_leaf: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM work_nodes
         WHERE run_id = ? AND kind = 'leaf' AND tree_job_id IS NOT NULL)",
    )
    .bind(run_id.to_string())
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    let limit = denial_limit(is_tree_leaf);
    tracing::warn!(
        run_id,
        tool = %tool_name,
        denials,
        "pretooluse-decision: denied action {denials}/{limit} for this run"
    );
    if denials < limit {
        return DenialCount::Counted(denials);
    }

    // Spawned and then awaited, for the same reason `pause_for_approval` is: terminating the run
    // kills the CLI whose hook script owns the connection this handler is answering, so the request
    // can vanish mid-handler and take an inline continuation with it.
    let state = state.clone();
    let tool_name = tool_name.to_owned();
    let _ = tokio::spawn(async move {
        if !finalize_termination(&state, run_id, "failed").await {
            return;
        }
        let _ = crate::feed::append(
            &state.pool,
            None,
            "run_stopped_probing",
            // The run is the line's subject; the summary does not repeat its raw id.
            &format!("a run was stopped after {denials} denied actions (last: {tool_name})"),
            Some(run_id),
            Some(&crate::feed::run_subject(&state.pool, run_id).await),
        )
        .await;
    })
    .await;
    DenialCount::Stopped
}

/// The judge stops a run by the road the denial limit uses — the termination in a task of its own
/// and awaited, for `count_denial_and_stop_a_prober`'s reason, and the caller then answers `deny`.
/// The terminal write of `spawn_run` loses its CAS, so no later judge event is born. A new run
/// status would have to be taught to the worktree GC and its test.
pub(super) async fn stop_by_judge(
    state: &AppState,
    run_id: i64,
    project_id: Option<&str>,
    phrase: String,
) {
    let state = state.clone();
    let project_id = project_id.map(str::to_owned);
    let _ = tokio::spawn(async move {
        if !finalize_termination(&state, run_id, "failed").await {
            return;
        }
        let summary = format!("run {run_id} was stopped ({phrase})");
        let subject = crate::feed::run_subject(&state.pool, run_id).await;
        let _ = crate::feed::append(
            &state.pool,
            project_id.as_deref(),
            "run_stopped_by_judge",
            &summary,
            Some(run_id),
            Some(&subject),
        )
        .await;
    })
    .await;
}

/// The judge's say on a hard deny, in enforce. Reached only on `DenialCount::Counted`, so the judge
/// may stop a run BEFORE the denial limit and never after it. The answer to the hook is the
/// classifier's `deny` whatever comes of this: the judge may only stop the run, tell the owner, or
/// leave the refusal — never an allow.
///
/// When the resolver stands aside (a resolution lineage, or a lineage read that failed or ran out
/// of time) nothing is written and the refusal stands: `deny` is the default, and parking for a
/// refusal nobody can approve would only end the run.
pub(super) async fn resolve_hard_deny(
    state: &AppState,
    run_id: i64,
    project_id: Option<&str>,
    action_class: &str,
    asked: &crate::judge::resolve::Asked,
    wait: Duration,
) {
    use crate::judge::resolve::{Event, Outcome};
    let Some(row) =
        crate::judge::resolve::ask_unless_resolution(&state.pool, &state.judge, asked, wait).await
    else {
        return;
    };
    // A hard deny's outcomes are deny, warn and stop, and nothing else, whatever the rule returned.
    // No opinion (a failure, the deadline, a missing probability) leaves the refusal as it is.
    let applied = row
        .judge_outcome
        .filter(|outcome| Event::HardDeny.outcomes().contains(outcome))
        .unwrap_or(Outcome::Deny);
    let phrase = crate::judge::resolve::phrase(applied, row.p);
    let enforced = applied != Outcome::Deny;
    // Written BEFORE the stop, as `resolve_park` does (cost and review queue): the stop kills
    // the CLI that holds this request's connection, which can drop this handler future mid-call, and
    // a row written after it would be lost with its cost.
    crate::judge::resolve::record_later(&state.pool, row.settled(applied, enforced));
    match applied {
        Outcome::Stop => stop_by_judge(state, run_id, project_id, phrase).await,
        // Contacting the owner on a hard deny is a feed line and never a pause; the run goes on.
        Outcome::Warn => {
            let summary = format!(
                "run {run_id} was refused a {action_class} action its task seems to need ({phrase})"
            );
            let subject = crate::feed::run_subject(&state.pool, run_id).await;
            let _ = crate::feed::append(
                &state.pool,
                project_id,
                "judge_needs_owner",
                &summary,
                Some(run_id),
                Some(&subject),
            )
            .await;
        }
        _ => {}
    }
}

/// What the resolver's answer at a park comes to, in enforce. `Some` is the hook's answer, always a
/// `deny`: the run is stopped, or refused without parking (a redirect). `None` is the park — the
/// default whenever the judge had no opinion, said "park", or said "explain" where a redirect is
/// not allowed. Never an allow.
pub(super) async fn resolve_park(
    state: &AppState,
    payload: &PreToolUsePayload,
    classification: &classifier::Classification,
    run: &RunSnapshot<'_>,
    row: crate::judge::resolve::ResolutionRow,
    wait: Option<Duration>,
) -> Option<Decision> {
    use crate::judge::resolve::{Event, Outcome, REDIRECTS_PER_LINEAGE};
    // A park's outcomes are explain, park and stop, never a correction, whatever the rule returned.
    let opinion = row
        .judge_outcome
        .filter(|outcome| Event::Park.outcomes().contains(outcome))
        .unwrap_or(Outcome::Park);
    // Never a redirect for what may never be approved (the ONE predicate, `judge_may_allow`), and
    // never past the lineage's ceiling. The ceiling's read is bounded by what is left of the hook's
    // budget; a read that fails or runs out counts as the ceiling spent, and the run parks. So does
    // a budget already spent (`wait` is `None`): no read is attempted and the ceiling is taken as
    // reached, never a fresh floor of time.
    let may_redirect = opinion == Outcome::Explain
        && crate::judge::judge_may_allow(
            &payload.tool_name,
            &payload.tool_input,
            Some(Path::new(run.cwd)),
            classification.action_class,
        )
        && match wait {
            None => false,
            Some(wait) => {
                tokio::time::timeout(
                    wait,
                    crate::judge::resolve::redirects_in_lineage(&state.pool, run.lineage_root),
                )
                .await
                .unwrap_or(REDIRECTS_PER_LINEAGE)
                    < REDIRECTS_PER_LINEAGE
            }
        };
    let applied = crate::judge::resolve::applied_park(opinion, may_redirect);
    let phrase = crate::judge::resolve::phrase(applied, row.p);
    let enforced = applied != Outcome::Park;
    // Written off the response path. The redirect ceiling is soft for exactly this reason: the next
    // call may count before this row lands, and the excess is one more refusal, never an action.
    crate::judge::resolve::record_later(&state.pool, row.settled(applied, enforced));
    match applied {
        Outcome::Stop => {
            stop_by_judge(state, run.run_id, run.project_id, phrase.clone()).await;
            Some(Decision {
                decision: "deny".to_owned(),
                reason: format!("{} ({phrase})", classification.reason),
            })
        }
        Outcome::Explain => {
            // Not counted toward the denial limit. Written down only if none is open:
            // `record_refused_action` swallows the one-open-per-run index.
            record_refused_action(
                state,
                payload,
                &payload.tool_name,
                // The owner reads this to decide whether to do it themselves, so it carries why the
                // classifier wanted approval, after the fixed sentence.
                &format!(
                    "{} Needed approval because: {}",
                    crate::execution::runs::CONTINUING_WITHOUT_IT,
                    classification.reason
                ),
            )
            .await;
            Some(Decision {
                decision: "deny".to_owned(),
                reason: crate::execution::runs::CONTINUING_WITHOUT_IT.to_owned(),
            })
        }
        _ => None,
    }
}

/// The whole `pending_approval` act: terminate the run, then record the proposal that makes the
/// pause actionable. These two belong together — a run parked in `awaiting_approval` with no
/// proposal can be neither approved nor rejected, and it goes on holding one of the project's
/// concurrency slots, permanently: the sweep spares `awaiting_approval`, and startup recovery only
/// reconciles rows left `running`. Hence the caller runs this as a detachable task rather than
/// inline in a request that may not survive its own side effects.
pub(super) async fn pause_for_approval(
    state: AppState,
    run_id: i64,
    tool_name: String,
    tool_input: String,
    reason: String,
    park: crate::proposals::ParkContext,
) {
    // Active termination: drive the run to `awaiting_approval` via the same atomic-handle-removal
    // arbiter cancellation uses (`finalize_termination`).
    if !finalize_termination(&state, run_id, "awaiting_approval").await {
        return;
    }

    let (session_id, project_id, job_id, stage) =
        sqlx::query_as::<_, (Option<String>, Option<String>, Option<i64>, Option<String>)>(
            "SELECT session_id, project_id, job_id, stage FROM runs WHERE id = ?",
        )
        .bind(run_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or((None, None, None, None));

    // A node of a job takes the other road entirely, and three shapes of node take three roads.
    //
    // An **item's** node is put down and the job carries on to the next item. A **review** node owns
    // no item and does not need one: its verdict is advisory (the gate decides ship/no-ship) and
    // everything it was going to read is already written, gated and checkpointed. A **replan** node
    // owns none either, and ending it hands the job to `stop_after_replan`, which stops it
    // `Stopped` rather than `Failed` so the rounds that DID run stay worth looking at.
    //
    // The rule underneath all three: **a node that asks already has an ending written for it**, and
    // the job's own handler picks it. Parking would add no safety — only a job that reads live,
    // holds a concurrency slot and does nothing, with no sign anywhere until a person goes looking.
    // (Review and replan nodes did park on harmless commands in practice, which is why they end.)
    //
    // The **plan** node still parks: the queue is what it produces, so there is nothing partial to
    // preserve and nothing to carry on to. Ending it would fail a job that a single answer turns
    // into a night's work, to save a slot that is bounded by a ceiling rather than blocking the
    // project.
    //
    // The mark is what decides for an item, and it is also step (2) of the skip — see
    // `skip_the_item`. Doing it here rather than inside keeps "did this run own an item?" and "put
    // it down" as one write: asking first and marking after would be a race with the same
    // cancel/reconcile the mark is already guarded against.
    //
    // Read HERE and not before the termination above, deliberately: `job_id` does not change when a
    // run ends, and moving the read earlier would put an extra query on the hot path of every
    // ordinary run's hook, which is nearly all of them.
    let road = match job_id {
        Some(job_id) if put_the_item_down(&state.pool, job_id, run_id).await => {
            Some((job_id, true))
        }
        Some(job_id) if NODES_THAT_GIVE_UP.contains(&stage.as_deref().unwrap_or_default()) => {
            Some((job_id, false))
        }
        _ => None,
    };
    if let Some((job_id, had_an_item)) = road {
        skip_the_item(
            state,
            SkippedItem {
                run_id,
                job_id,
                session_id,
                project_id,
                tool_name,
                tool_input,
                reason,
                had_an_item,
            },
        )
        .await;
        return;
    }

    let recorded = crate::proposals::create_action_approval_with_context(
        &state.pool,
        run_id,
        session_id.as_deref(),
        project_id.as_deref(),
        &tool_name,
        &reason,
        Some(&tool_input),
        &park,
    )
    .await;

    if let Ok(proposal_id) = &recorded {
        advise_on_proposal(&state, *proposal_id, &tool_name, &reason, &tool_input);
    }

    if let Err(error) = recorded {
        tracing::warn!(
            run_id,
            %error,
            "pretooluse-decision: failed to record action-approval proposal"
        );
        let _ = crate::feed::append(
            &state.pool,
            project_id.as_deref(),
            "proposal_record_failed",
            &format!("failed to record action-approval proposal: {error}"),
            Some(run_id),
            Some(&crate::feed::run_subject(&state.pool, run_id).await),
        )
        .await;

        // Warning alone would leave the run parked in `awaiting_approval` with nothing to approve or
        // reject, holding one of the project's concurrency slots: the sweep spares that status on
        // purpose, because a run with a PENDING proposal is resumable, and
        // `reconcile_stranded_approvals` only tells the two apart at startup.
        //
        // So undo the pause. `interrupted` is the status startup recovery already uses for exactly
        // this shape, and the slot is free immediately. Guarded on the status this function set, so
        // a cancel that arrived in the meantime keeps the last word.
        let rolled_back = sqlx::query(
            "UPDATE runs SET status = 'interrupted', completed_at = ?
             WHERE id = ? AND status = 'awaiting_approval'",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(run_id)
        .execute(&state.pool)
        .await;
        crate::transition::record_query(
            &state.pool,
            &rolled_back,
            run_id,
            "awaiting_approval",
            "interrupted",
        )
        .await;
        // The pause was undone: wake the runs topic (a spurious hint is harmless).
        nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
        match rolled_back {
            Ok(result) if result.rows_affected() == 1 => tracing::warn!(
                run_id,
                "pretooluse-decision: rolled the unapprovable pause back to interrupted"
            ),
            Ok(_) => {}
            Err(rollback_error) => tracing::error!(
                run_id,
                %rollback_error,
                "pretooluse-decision: could not roll back an unapprovable pause — this project is blocked until restart"
            ),
        }
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn a_tree_leaf_gets_the_wider_allowance() {
        assert_eq!(denial_limit(false), DENIAL_LIMIT);
        assert_eq!(denial_limit(true), TREE_LEAF_DENIAL_LIMIT);
        assert_eq!(TREE_LEAF_DENIAL_LIMIT, 6);
    }

    #[test]
    fn a_project_refusal_is_not_counted_but_every_other_class_is() {
        assert!(!counts_toward_limit("project-denied"));
        assert!(!counts_toward_limit("leaf-cargo"));
        assert!(counts_toward_limit("destructive"));
        assert!(counts_toward_limit("executes-on-next-command"));
    }

    async fn run_row(state: &AppState) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'worktree', '2026-11-11T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn a_tree_leaf_run_is_still_counted_after_the_ordinary_limit() {
        let state = crate::channels::testkit::state().await;
        let leaf = run_row(&state).await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES ('n1', 'n1', 2, 'leaf', 't', 'g', 'running', ?, 'tj', 'x', 'x')",
        )
        .bind(leaf.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        let ordinary = run_row(&state).await;

        for attempt in 1..DENIAL_LIMIT {
            let counted = count_denial_and_stop_a_prober(&state, ordinary, "Bash").await;
            assert_eq!(counted, DenialCount::Counted(attempt));
        }
        let at_limit = count_denial_and_stop_a_prober(&state, ordinary, "Bash").await;
        assert_eq!(at_limit, DenialCount::Stopped);

        for attempt in 1..TREE_LEAF_DENIAL_LIMIT {
            let counted = count_denial_and_stop_a_prober(&state, leaf, "Bash").await;
            assert_eq!(counted, DenialCount::Counted(attempt));
        }
        let at_limit = count_denial_and_stop_a_prober(&state, leaf, "Bash").await;
        assert_eq!(at_limit, DenialCount::Stopped);
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    /// Rolling back an unapprovable pause wakes the runs topic.
    ///
    /// The wake bus is process-global, so the assertion is `>= 1`, never an exact delta.
    #[tokio::test]
    async fn wake_signal_pause_for_approval_bumps_runs() {
        let state = crate::channels::testkit::state().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'worktree', '2026-10-19T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let task =
            tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(60)).await });
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        // Make recording the proposal fail, so the pause is rolled back.
        sqlx::query("DROP TABLE proposal_events")
            .execute(&state.pool)
            .await
            .unwrap();

        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        let before = *rx.borrow();

        pause_for_approval(
            state.clone(),
            run_id,
            "Bash".to_string(),
            "{}".to_string(),
            "wake test".to_string(),
            crate::proposals::ParkContext::default(),
        )
        .await;

        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }
}
