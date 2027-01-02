//! `GitExecutor`, the queue's executor, and the merge gate it runs before publishing.

use super::*;

/// The `VcsExecutor` the daemon actually runs.
pub struct GitExecutor {
    pub timeout: Duration,
    /// Where a gated merge records its measurement (`verify_runs`). `None` (the `Default`) records
    /// nothing.
    pub pool: Option<sqlx::SqlitePool>,
    /// The verification executor a merge's `scope` gate is submitted to.
    /// `None` - what `Default` gives - means every merge takes the full gate, which is how a test
    /// that never installed one behaves.
    pub verify: Option<std::sync::Arc<crate::verify::exec::Executor>>,
}

impl Default for GitExecutor {
    fn default() -> Self {
        Self {
            timeout: OPERATION_TIMEOUT,
            pool: None,
            verify: None,
        }
    }
}

/// What `gate_the_merge` did, because the caller owes the publish a git budget when something ran
/// and owes the post-merge gate a cover mark when the FULL gate ran on a merge it would repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MergeGate {
    /// `gate_before_publish` is off and no integration step is active: nothing was measured.
    Skipped,
    /// The full `gate_command` ran and passed; the post-merge gate is not in play.
    Full,
    /// The full `gate_command` ran and passed on a merge into the land target while
    /// `gate_after_land` is on: once published, that sha need not be gated again.
    FullCovering,
    /// A `scope` verification ran (or found nothing to run). The post-merge gate still owes the full
    /// gate on this sha.
    Scope,
}

impl MergeGate {
    pub(super) fn measured(self) -> bool {
        self != MergeGate::Skipped
    }
}

#[async_trait::async_trait]
impl crate::execution::vcs::VcsExecutor for GitExecutor {
    async fn landed_sha(&self, request: &crate::execution::vcs::ClaimedRequest) -> Option<String> {
        let crate::execution::vcs::Op::Merge { source, target } = &request.op else {
            return None;
        };
        let root = Path::new(&request.project_root);
        let deadline = std::time::Instant::now() + self.timeout;
        let source_ref = format!("refs/heads/{}", source.as_str());
        let target_ref = format!("refs/heads/{}", target.as_str());
        // A source that no longer resolves is an error from `is_ancestor` and reads as "not landed".
        if is_ancestor(root, &source_ref, &target_ref, deadline)
            .await
            .unwrap_or(false)
        {
            return revision(root, &target_ref, deadline).await.ok();
        }
        // A squash landing is invisible to ancestry: it is found by its trailers.
        landing_of(root, &source_ref, &target_ref, deadline)
            .await
            .ok()
            .flatten()
    }

    async fn execute(&self, request: &crate::execution::vcs::ClaimedRequest) -> Outcome {
        let project_root = Path::new(&request.project_root);
        // The budget starts here, once. Every git command inside the operation spends from it.
        let deadline = std::time::Instant::now() + self.timeout;
        // Logged with the project so a merge in the daemon log names the repository it ran against.
        tracing::info!(
            vcs_request_id = request.id,
            project_id = %request.project_id,
            op = request.op.kind(),
            "vcs: executing"
        );
        // A backstop behind `vcs::resolve_repo` (which uses `repo_key`): `git -C <dir>` walks UP, so a
        // root that stopped being a repository since submission would run the whole operation against
        // an enclosing one. Existence, not `is_file()`: a project root is a main checkout, whose
        // `.git` is a directory.
        if tokio::fs::metadata(project_root.join(".git"))
            .await
            .is_err()
        {
            return Outcome::Failed {
                reason: format!(
                    "{} is not a git repository; check the project's root and resubmit",
                    project_root.display()
                ),
                exit_code: None,
                output_tail: String::new(),
            };
        }
        // Deliberately exhaustive with no `_` arm: a wildcard here would let a variant ship with no
        // executor and no compile error — a request that queues, claims the repository, and reports
        // success having done nothing.
        match &request.op {
            crate::execution::vcs::Op::Merge { source, target } => {
                // A resolver's output is verified BEFORE it is merged, and only a resolver's. See
                // `verify_resolution` for what is checked and why the checks are shaped that way.
                if request.from_resolution
                    && let Err(outcome) =
                        verify_resolution(project_root, source.as_str(), deadline).await
                {
                    return outcome;
                }
                // Every other merge is scanned for committed conflict markers too: a marker can
                // arrive through any branch, not only a resolver's (ticket #908).
                if !request.from_resolution
                    && let Err(outcome) =
                        verify_no_markers(project_root, source.as_str(), target.as_str(), deadline)
                            .await
                {
                    return outcome;
                }
                // A landing becomes one single-parent commit (`squash.rs`); a refresh stays a merge.
                let integration = request
                    .integration_branch
                    .as_ref()
                    .map(|branch| branch.as_str());
                let landing = is_landing(source.as_str(), target.as_str(), integration);
                if landing
                    && let Some(sha) = squash_landed_target(
                        project_root,
                        source.as_str(),
                        target.as_str(),
                        deadline,
                    )
                    .await
                {
                    return Outcome::Succeeded {
                        sha: Some(sha),
                        output_tail: format!(
                            "{} is already landed in {}",
                            source.as_str(),
                            target.as_str()
                        ),
                    };
                }
                let source_before = revision(
                    project_root,
                    &format!("refs/heads/{}", source.as_str()),
                    deadline,
                )
                .await
                .ok();
                let mut map_audit = None;
                let merged = compute_merge(
                    project_root,
                    source.as_str(),
                    target.as_str(),
                    deadline,
                    &mut map_audit,
                )
                .await;
                // Recorded before the outcome is acted on: what the merge decided about the test
                // map holds whether or not it is published afterwards.
                if let (Some(pool), Some(audit)) = (self.pool.as_ref(), map_audit.as_ref()) {
                    record_map_audit(pool, request, source.as_str(), target.as_str(), audit).await;
                }
                match merged {
                    Ok(mut computed) => {
                        // Read now: the integration steps move `computed.new` off the merge.
                        let landed_tip = if landing && computed.new != computed.old {
                            match merged_tip(
                                project_root,
                                &computed,
                                source_before.as_deref(),
                                deadline,
                            )
                            .await
                            {
                                Ok(tip) => Some(tip),
                                Err(outcome) => return outcome,
                            }
                        } else {
                            None
                        };
                        // Integration steps: only a merge INTO the integration
                        // branch runs them, and only when it moved the target. A project with no
                        // active step passes through here untouched.
                        let steps = match integration_steps_of(&request.project_id) {
                            Ok(steps) => steps,
                            Err(outcome) => return outcome,
                        };
                        let mut step_reports: Vec<StepReport> = Vec::new();
                        let mut deadline = deadline;
                        // The map blob a combined step-and-map approval already covered.
                        let mut map_approved_with_steps: Option<String> = None;
                        if !steps.is_empty()
                            && computed.new != computed.old
                            && lands_on_the_integration_branch(request, target)
                        {
                            // A branch that changes what a step runs waits for the owner, before
                            // anything it changed is executed. `approved_map_blob` carries the
                            // approved content token, as it does for the test map.
                            match changed_step_inputs(project_root, &steps, &computed, deadline)
                                .await
                            {
                                Err(outcome) => return outcome,
                                Ok(Some(pin)) => {
                                    // The one approval slot cannot hold two tokens: a branch that
                                    // also changes the test map waits once, for `<pin>+<blob>`.
                                    let map_now =
                                        match map_change(project_root, &computed, deadline).await {
                                            Ok(blob) => blob,
                                            Err(outcome) => return outcome,
                                        };
                                    let (token, files) = match &map_now {
                                        Some(blob) => (
                                            format!("{}+{blob}", pin.token),
                                            format!(
                                                "{}, {}",
                                                pin.files.join(", "),
                                                crate::tests_map::MAP_FILE
                                            ),
                                        ),
                                        None => (pin.token.clone(), pin.files.join(", ")),
                                    };
                                    if request.approved_map_blob.as_deref() != Some(token.as_str())
                                    {
                                        return Outcome::AwaitingOwner {
                                            reason: format!(
                                                "this merge changes {files} which an integration step runs; it lands once the owner approves it"
                                            ),
                                            map_blob: token,
                                        };
                                    }
                                    map_approved_with_steps = map_now;
                                }
                                Ok(None) => {}
                            }
                            let done = match run_integration_steps(
                                &StepRun {
                                    integration: &integration_worktree(project_root),
                                    base: &computed.old,
                                    merge: &computed.new,
                                    source: source.as_str(),
                                    target: target.as_str(),
                                },
                                &steps,
                                self.timeout,
                            )
                            .await
                            {
                                Ok(done) => done,
                                Err(outcome) => return outcome,
                            };
                            if let Some(sha) = done.commit {
                                computed.new = sha;
                            }
                            step_reports = done.reports;
                            // Steps may outlast the git budget fixed at the start: the git
                            // commands that follow get a fresh one, as they do after the gate.
                            deadline = std::time::Instant::now() + self.timeout;
                        }
                        // A merge that changes the test map waits for the owner, before the gate (the
                        // map configures it). Only a merge INTO the integration branch asks, judged
                        // on the tip AFTER the steps; it passes only when the owner approved exactly
                        // this content.
                        match map_change(project_root, &computed, deadline).await {
                            Err(outcome) => return outcome,
                            Ok(Some(blob))
                                if lands_on_the_integration_branch(request, target)
                                    && request.approved_map_blob.as_deref()
                                        != Some(blob.as_str())
                                    && map_approved_with_steps.as_deref()
                                        != Some(blob.as_str()) =>
                            {
                                return Outcome::AwaitingOwner {
                                    reason: format!(
                                        "this merge changes {}; it lands once the owner approves it",
                                        crate::tests_map::MAP_FILE
                                    ),
                                    map_blob: blob,
                                };
                            }
                            Ok(_) => {}
                        }
                        // Before the gate: a tree the test map does not cover is refused without
                        // spending a test run on it.
                        if lands_on_the_integration_branch(request, target)
                            && let Err(outcome) =
                                refuse_unclaimed_files(project_root, &computed, deadline).await
                        {
                            return outcome;
                        }
                        // Every merge, catch-ups included, after the integration steps ran: a key
                        // collision the target does not have stops it here.
                        if let Err(outcome) =
                            refuse_merge(project_root, &computed.old, &computed.new, deadline).await
                        {
                            return outcome;
                        }
                        // One commit for everything above (merge and integration steps), made before
                        // the gate so the measured sha is the published one.
                        if let Some(tip) = landed_tip.as_deref()
                            && let Err(outcome) = squash_landing(
                                project_root,
                                self.pool.as_ref(),
                                &request.project_id,
                                source.as_str(),
                                tip,
                                &mut computed,
                                deadline,
                            )
                            .await
                        {
                            return outcome;
                        }
                        // Measured on the commit left at the integration worktree's HEAD — the
                        // tree `target` is about to become — and BEFORE `publish` moves
                        // anything. `integration_worktree`, not `prepare_integration_worktree`, which
                        // would reset the checkout being measured. Only a merge INTO the integration
                        // branch can take the combined rule.
                        let land_target = request
                            .integration_branch
                            .as_ref()
                            .map(|branch| branch.as_str())
                            .filter(|branch| *branch == target.as_str());
                        // Master moved since this resolution was gated, and the merge is clean:
                        // the scope gate also measures the files master changed meanwhile.
                        let moved = master_delta(
                            self.pool.as_ref(),
                            request,
                            project_root,
                            &computed.old,
                            deadline,
                        )
                        .await;
                        let measured = match gate_the_merge_into(
                            self.pool.as_ref(),
                            request.id,
                            &request.project_id,
                            project_root,
                            &integration_worktree(project_root),
                            crate::state::DEFAULT_GATE_TIMEOUT,
                            crate::state::DEFAULT_GATE_TIMEOUT,
                            land_target,
                            self.verify.as_ref(),
                            !steps.is_empty() && lands_on_the_integration_branch(request, target),
                            Some(target.as_str()),
                            Some(source.as_str()),
                            &moved,
                        )
                        .await
                        {
                            Ok(measured) => measured,
                            Err(outcome) => return outcome,
                        };
                        // A gate that RAN buys the publish a fresh git budget (a gate may outlast the
                        // 300s `deadline` and spawns no git, so it must not spend it); an ungated
                        // merge keeps the one deadline it had.
                        let publishing = if measured.measured() {
                            std::time::Instant::now() + self.timeout
                        } else {
                            deadline
                        };
                        let outcome =
                            publish(project_root, target.as_str(), computed, publishing).await;
                        // Marked only AFTER the publish: a lost CAS leaves the measured sha off
                        // the target, and a mark on it would break the post-merge gate's range.
                        if measured == MergeGate::FullCovering
                            && let Outcome::Succeeded { sha: Some(sha), .. } = &outcome
                            && let Some(pool) = self.pool.as_ref()
                            && let Err(error) = crate::verify::postgate::mark_covered(
                                pool,
                                &request.project_id,
                                target.as_str(),
                                sha,
                            )
                            .await
                        {
                            tracing::warn!(
                                vcs_request_id = request.id,
                                %error,
                                "could not mark the published merge as covered; the post-merge \
                                 gate will run again"
                            );
                        }
                        // One feed line per step that changed files, only for a land that went
                        // through. Best effort, like every feed row here.
                        if matches!(outcome, Outcome::Succeeded { .. })
                            && let Some(pool) = self.pool.as_ref()
                        {
                            for report in step_reports.iter().filter(|r| !r.changed.is_empty()) {
                                let listed = report
                                    .changed
                                    .iter()
                                    .take(5)
                                    .cloned()
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let more = report.changed.len().saturating_sub(5);
                                let files = if more > 0 {
                                    format!("{listed} +{more}")
                                } else {
                                    listed
                                };
                                let _ = crate::feed::append(
                                    pool,
                                    Some(request.project_id.as_str()),
                                    "integration_step",
                                    &format!(
                                        "integration step `{}` changed {} file(s) for {}: {files}",
                                        report.id,
                                        report.changed.len(),
                                        source.as_str()
                                    ),
                                    request.run_id,
                                    Some(&crate::feed::Subject::Vcs(request.id)),
                                )
                                .await;
                            }
                        }
                        outcome
                    }
                    // Computing failed, which IS how this request ended — except that a conflict of a
                    // run's merge into its own checked-out branch is staged in that worktree.
                    Err(outcome) => {
                        let own = match (&outcome, request.run_id, self.pool.as_ref()) {
                            (Outcome::Escalated { .. }, Some(run_id), Some(pool)) => {
                                sqlx::query_scalar::<_, String>("SELECT cwd FROM runs WHERE id = ?")
                                    .bind(run_id)
                                    .fetch_optional(pool)
                                    .await
                                    .ok()
                                    .flatten()
                            }
                            _ => None,
                        };
                        match own {
                            Some(cwd) => {
                                stage_conflict_in_own_worktree(
                                    project_root,
                                    Path::new(&cwd),
                                    source.as_str(),
                                    target.as_str(),
                                    outcome,
                                    deadline,
                                )
                                .await
                            }
                            None => outcome,
                        }
                    }
                }
            }
            crate::execution::vcs::Op::Push { remote, branch } => {
                self.push_when_gated_green(request, remote.as_str(), branch.as_str(), deadline)
                    .await
            }
            crate::execution::vcs::Op::Tag { name, at } => {
                tag(project_root, name.as_str(), at.as_str(), deadline).await
            }
            crate::execution::vcs::Op::Fetch { remote } => {
                fetch(project_root, remote.as_str(), deadline).await
            }
            crate::execution::vcs::Op::BranchDelete { branch } => {
                if let Some(pool) = self.pool.as_ref()
                    && let Some(reason) = crate::execution::land::delete_refusal(
                        pool,
                        &request.project_id,
                        branch.as_str(),
                    )
                    .await
                {
                    return Outcome::Failed {
                        reason,
                        exit_code: None,
                        output_tail: String::new(),
                    };
                }
                let judged_against = request
                    .integration_branch
                    .as_ref()
                    .map(|integration| integration.as_str());
                branch_delete(project_root, branch.as_str(), judged_against, deadline).await
            }
            crate::execution::vcs::Op::Rebase {
                branch,
                onto,
                worktree,
            } => {
                // The project's permissions are read only when the requester named a worktree, so
                // a rebase that cannot use the grant never depends on it. `git_ops` fails closed
                // (unreadable = nothing declared), and no database means no grant: the grant widens
                // what the queue does, so it never opens on a guess. Who the declaration covers was
                // judged by the hook.
                let granted = match (worktree.as_ref(), self.pool.as_ref()) {
                    (Some(_), Some(pool)) => {
                        crate::project::policy::git_ops(pool, &request.project_id)
                            .await
                            .iter()
                            .any(|(kind, _)| kind == crate::execution::vcs::REBASE_OWN_WORKTREE)
                    }
                    _ => false,
                };
                let own_worktree = worktree.as_deref().filter(|_| granted);
                rebase(
                    project_root,
                    branch.as_str(),
                    onto.as_str(),
                    own_worktree.map(Path::new),
                    deadline,
                )
                .await
            }
            // No gate here: a revert returns a tree that has been green before, and the post-merge
            // gate measures the new tip like any other. A revert that changes the test map still
            // waits for the owner, exactly as the merge it undoes did.
            crate::execution::vcs::Op::Revert { merge_sha, target } => {
                let computed = match compute_revert(
                    project_root,
                    merge_sha.as_str(),
                    target.as_str(),
                    deadline,
                )
                .await
                {
                    Ok(computed) => computed,
                    Err(outcome) => return outcome,
                };
                match map_change(project_root, &computed, deadline).await {
                    Err(outcome) => return outcome,
                    Ok(Some(blob))
                        if lands_on_the_integration_branch(request, target)
                            && request.approved_map_blob.as_deref() != Some(blob.as_str()) =>
                    {
                        return Outcome::AwaitingOwner {
                            reason: format!(
                                "this revert changes {}; it lands once the owner approves it",
                                crate::tests_map::MAP_FILE
                            ),
                            map_blob: blob,
                        };
                    }
                    Ok(_) => {}
                }
                publish(project_root, target.as_str(), computed, deadline).await
            }
            // Daemon-only: fast-forwards the release branch to the last green sha of `from`.
            crate::execution::vcs::Op::Promote { from, to } => {
                self.promote(request, from.as_str(), to.as_str(), deadline)
                    .await
            }
            // Daemon-only: an automation rule's push of one green sha, as a fast-forward.
            crate::execution::vcs::Op::PushSha {
                remote,
                branch,
                sha,
            } => {
                self.push_sha_by_automation(
                    request,
                    remote.as_str(),
                    branch.as_str(),
                    sha.as_str(),
                    deadline,
                )
                .await
            }
            // Saves the branch and/or worktree under `refs/nucleos/discarded/`, then removes them.
            crate::execution::vcs::Op::Discard { branch, worktree } => {
                discard::discard(
                    self.pool.as_ref(),
                    request,
                    project_root,
                    branch.as_ref(),
                    worktree.as_deref(),
                    deadline,
                )
                .await
            }
        }
    }
}

impl GitExecutor {
    /// Executes an automation's `push-sha`: the rule that queued it is read again here, and the push
    /// only happens while that rule still exists, still pushes and is still switched on.
    ///
    /// Fails closed: a missing rule, database or unreadable `automations` document fails the request
    /// without touching the network and settles the firing as `skipped`. Otherwise [`push_sha_ff`]
    /// (never forced) settles it as `pushed`, `rejected`, `diverged` or `failed`; a divergence opens
    /// `remote-diverged:<branch>` and a push that lands closes it.
    async fn push_sha_by_automation(
        &self,
        request: &crate::execution::vcs::ClaimedRequest,
        remote: &str,
        branch: &str,
        sha: &str,
        deadline: std::time::Instant,
    ) -> Outcome {
        use crate::automations::firings;
        let fail = |reason: String| Outcome::Failed {
            reason,
            exit_code: None,
            output_tail: String::new(),
        };
        let project_id = request.project_id.as_str();
        let Some(pool) = self.pool.as_ref() else {
            return fail(
                "a push-sha needs the daemon's database, and this executor has none".to_owned(),
            );
        };
        let rule: Option<String> = match sqlx::query_scalar(
            "SELECT automation_rule FROM vcs_requests WHERE id = ?",
        )
        .bind(request.id)
        .fetch_optional(pool)
        .await
        {
            Ok(rule) => rule.flatten(),
            Err(error) => {
                return fail(format!(
                    "the automation rule of this push-sha could not be read, so nothing was pushed: {error}"
                ));
            }
        };
        let Some(rule) = rule else {
            return fail(
                "this push-sha names no automation rule, so nothing was pushed".to_owned(),
            );
        };
        let settle = |outcome: &'static str, detail: String| {
            let rule = rule.clone();
            async move {
                match firings::settle(pool, project_id, &rule, sha, outcome, &detail).await {
                    Ok(Some(firing)) => firings::announce(pool, &firing).await,
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(vcs_request_id = request.id, %error, "could not settle a push firing")
                    }
                }
            }
        };
        let still_pushes = match crate::project::rules::automations(project_id) {
            Ok(document) => document.rule(&rule).is_some_and(|found| {
                found.enabled && matches!(found.action, crate::automations::Action::Push { .. })
            }),
            Err(error) => {
                let reason = format!(
                    "the project's automations could not be read, so nothing was pushed: {error}"
                );
                settle(firings::SKIPPED, reason.clone()).await;
                return fail(reason);
            }
        };
        if !still_pushes {
            let reason =
                format!("the automation `{rule}` is gone or switched off, so nothing was pushed");
            settle(firings::SKIPPED, reason.clone()).await;
            return fail(reason);
        }

        let project_root = Path::new(&request.project_root);
        let (outcome, verdict) =
            push_sha_ff(project_root, remote, branch, sha.to_owned(), deadline).await;
        let now = chrono::Utc::now();
        let (settled, detail) = match &verdict {
            PushVerdict::Pushed => (firings::PUSHED, format!("{remote}/{branch}")),
            PushVerdict::Rejected => (
                firings::REJECTED,
                format!("{remote}/{branch} moved on; not a fast-forward"),
            ),
            PushVerdict::Diverged { remote_sha } => (
                firings::DIVERGED,
                format!("{remote}/{branch} is at {remote_sha}, on another line of history"),
            ),
            PushVerdict::Other => (
                firings::FAILED,
                match &outcome {
                    Outcome::Failed { reason, .. } => reason.clone(),
                    _ => "the push did not complete".to_owned(),
                },
            ),
        };
        settle(settled, detail).await;
        match &verdict {
            PushVerdict::Diverged { remote_sha } => {
                let detail = serde_json::json!({
                    "branch": branch,
                    "remote": remote,
                    "local_sha": sha,
                    "remote_sha": remote_sha,
                });
                if let Err(error) = crate::task_claims::machine::open_remote_diverged_ticket(
                    pool, project_id, branch, detail, now,
                )
                .await
                {
                    tracing::warn!(vcs_request_id = request.id, %error, "could not open remote-diverged");
                }
            }
            PushVerdict::Pushed => {
                let _ = crate::task_claims::machine::close_remote_diverged(
                    pool,
                    project_id,
                    branch,
                    "an automation pushed the branch as a fast-forward",
                    now,
                )
                .await;
            }
            PushVerdict::Rejected | PushVerdict::Other => {}
        }
        outcome
    }

    /// Moves the release branch (`to`) to the last sha the post-merge gate proved green on `from`.
    ///
    /// `to` must be the project's published `release_branch`. No green sha parks the request
    /// (`AwaitingGate`); a release branch that is not an ancestor of the green sha is never touched:
    /// the request fails and the `release-diverged` incident opens. Otherwise it fast-forwards through
    /// the ordinary publish path, then makes a best-effort push of the release branch only.
    async fn promote(
        &self,
        request: &crate::execution::vcs::ClaimedRequest,
        from: &str,
        to: &str,
        deadline: std::time::Instant,
    ) -> Outcome {
        let fail = |reason: String| Outcome::Failed {
            reason,
            exit_code: None,
            output_tail: String::new(),
        };
        let project_root = Path::new(&request.project_root);
        let Some(pool) = self.pool.as_ref() else {
            return fail(
                "a promote needs the daemon's database, and this executor has none".to_owned(),
            );
        };
        let rules = match crate::project::rules::autopilot(&request.project_id) {
            Ok(rules) => rules,
            Err(error) => {
                return fail(format!(
                    "the stored rules of this project could not be read, so nothing was promoted: {error}"
                ));
            }
        };
        if rules.release_branch() != Some(to) {
            return fail(format!(
                "{to} is not this project's release branch, so nothing was promoted"
            ));
        }
        let from_tip = match revision(project_root, &format!("refs/heads/{from}"), deadline).await {
            Ok(sha) => sha,
            Err(outcome) => return outcome,
        };
        let green = match crate::verify::postgate::load(pool, &request.project_id).await {
            Ok(Some(state)) if state.target == from => {
                state.promotable_green(project_root, deadline).await
            }
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(
                    vcs_request_id = request.id,
                    %error,
                    "could not read the post-land gate's state; parking the promote"
                );
                None
            }
        };
        let Some(green) = green else {
            return Outcome::AwaitingGate {
                sha: from_tip.clone(),
                reason: format!(
                    "{from} is at {from_tip}, and the post-land gate has no green sha for it yet; \
                     the promote waits for the gate and goes by itself once there is one"
                ),
            };
        };
        let release_tip = match revision(project_root, &format!("refs/heads/{to}"), deadline).await
        {
            Ok(sha) => sha,
            Err(outcome) => return outcome,
        };
        if release_tip == green {
            // A crash, or a failed dispatch, after the publish leaves the release here with no
            // event sent. The retry sends it: the firing key (`green:<sha>`) makes it idempotent.
            let _ = crate::automations::dispatch(
                pool,
                &request.project_id,
                crate::automations::Event::Promoted {
                    sha: green.clone(),
                    branch: to.to_owned(),
                },
            )
            .await;
            crate::tree_job::open::sweep_after_proof(pool);
            return Outcome::Succeeded {
                sha: Some(green),
                output_tail: format!("{to} is already at the green sha"),
            };
        }
        match is_ancestor(project_root, &release_tip, &green, deadline).await {
            Ok(true) => {}
            Ok(false) => {
                let detail = serde_json::json!({
                    "release": to,
                    "release_sha": release_tip,
                    "from": from,
                    "green": green,
                });
                if let Err(error) = crate::task_claims::machine::open_release_diverged_ticket(
                    pool,
                    &request.project_id,
                    detail,
                    chrono::Utc::now(),
                )
                .await
                {
                    tracing::warn!(vcs_request_id = request.id, %error, "could not open release-diverged");
                }
                return fail(format!(
                    "{to} is at {release_tip}, which is not an ancestor of the green sha {green} of \
                     {from}; {to} was not touched"
                ));
            }
            Err(error) => return fail(error),
        }
        let computed = Computed {
            old: release_tip,
            new: green.clone(),
            output_tail: format!("fast-forwarded {to} to {green}"),
        };
        let outcome = publish(project_root, to, computed, deadline).await;
        if matches!(outcome, Outcome::Succeeded { .. }) {
            let _ = crate::task_claims::machine::close_release_diverged(
                pool,
                &request.project_id,
                "the release branch was promoted",
                chrono::Utc::now(),
            )
            .await;
            // Whether the promoted sha leaves the machine is the owner's call, made in the project's
            // automations (a `push` rule on `published_green`). Best effort: the promotion is done.
            let _ = crate::automations::dispatch(
                pool,
                &request.project_id,
                crate::automations::Event::Promoted {
                    sha: green,
                    branch: to.to_owned(),
                },
            )
            .await;
            // What this promotion proved landed may now be cleaned up; detached, so it cannot fail
            // or delay the promotion.
            crate::tree_job::open::sweep_after_proof(pool);
        }
        outcome
    }

    /// A push never waits in its caller's face: with `gate_after_land` on, a push of the project's
    /// integration branch goes out at once when the post-land gate has judged the sha green, and
    /// otherwise parks (`Outcome::AwaitingGate`) until the gate turns green - the gate's green writes
    /// requeue the row (`vcs::release_awaiting_gate`) and the push then re-resolves and re-decides.
    ///
    /// When no green holds the tip but the newest one behind it is ahead of the remote, that green
    /// is pushed (a fast-forward) and the request still parks on the tip: every later green
    /// releases it again, so the remote follows the gate instead of waiting for a gate that holds
    /// the latest tip.
    ///
    /// Stored rules that cannot be read refuse the push (nothing leaves); a post-land gate state that
    /// cannot be read parks it. The sha is resolved once, and that same sha is what is pushed.
    async fn push_when_gated_green(
        &self,
        request: &crate::execution::vcs::ClaimedRequest,
        remote: &str,
        branch: &str,
        deadline: std::time::Instant,
    ) -> Outcome {
        let project_root = Path::new(&request.project_root);
        let Some(pool) = self.pool.as_ref() else {
            return push(project_root, remote, branch, deadline).await;
        };
        // With no `gate_command` no gate will ever run, so a push parked for it would wait for ever: that
        // case pushes at once. Rules that cannot be read are a different case: whether the project wants
        // its pushes gated is unknown, so nothing is pushed (the same safe side as the merge gate).
        let gate_after_land = match crate::project::rules::autopilot(&request.project_id) {
            Ok(rules) => rules.gate_after_land && rules.gate_command.is_some(),
            Err(error) => {
                return Outcome::Failed {
                    reason: format!(
                        "the stored rules of this project could not be read, so whether this push \
                         waits for the post-land gate is unknown and nothing was pushed: {error}"
                    ),
                    exit_code: None,
                    output_tail: String::new(),
                };
            }
        };
        if !gate_after_land {
            return push(project_root, remote, branch, deadline).await;
        }
        let on_the_integration_branch = matches!(
            crate::execution::land::integration_branch(
                pool,
                &request.project_id,
                project_root,
                deadline,
            )
            .await,
            Ok(integration) if integration.as_str() == branch
        );
        if !on_the_integration_branch {
            return push(project_root, remote, branch, deadline).await;
        }
        let sha = match revision(project_root, &format!("refs/heads/{branch}"), deadline).await {
            Ok(sha) => sha,
            Err(outcome) => return outcome,
        };
        let state = match crate::verify::postgate::load(pool, &request.project_id).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(
                    vcs_request_id = request.id,
                    %error,
                    "could not read the post-land gate's state; parking the push of the \
                     integration branch until it can be"
                );
                None
            }
        };
        let green = match &state {
            Some(state) => green_descendant(state, project_root, &sha, deadline).await,
            None => None,
        };
        if let Some(green) = green {
            return push_sha(project_root, remote, branch, green, deadline).await;
        }
        // No green holds the tip, but one behind it may still be ahead of the remote: it goes out
        // now, and the request keeps waiting for the tip. Each land during a long gate would
        // otherwise postpone the whole push by another gate cycle.
        let mut pushed_behind = None;
        if let Some(state) = &state
            && let Some(behind) =
                green_behind_tip(state, project_root, remote, branch, &sha, deadline).await
        {
            match push_sha(project_root, remote, branch, behind.clone(), deadline).await {
                Outcome::Succeeded { .. } => pushed_behind = Some(behind),
                other => tracing::warn!(
                    vcs_request_id = request.id,
                    green = %behind,
                    outcome = ?other,
                    "could not push the green behind the tip; parking the push"
                ),
            }
        }
        let pushed = pushed_behind
            .map(|green| format!("; {green}, green and behind it, was pushed and the rest"))
            .unwrap_or_else(|| "; the push".to_owned());
        Outcome::AwaitingGate {
            sha: sha.clone(),
            reason: format!(
                "{branch} is at {sha}, which the post-land gate has not judged green{pushed} \
                 waits for the post-land gate and goes out by itself once it is"
            ),
        }
    }
}

/// Measures the computed merge before it is published, when the project asked to be.
///
/// The commit measured is HEAD of the integration worktree, detached there by `compute_merge`, and
/// `target` has not moved, so a red gate costs a refusal and no revert. Returns which measurement
/// happened (`MergeGate`), since a publish after a long gate is owed its own git budget.
///
/// Refuses (never publishes unmeasured) when stored rules exist but cannot be read, when
/// `gate_before_publish` names no `gate_command`, and when the gate `Errored` ("could not measure"
/// is not "passed"). A red gate is `Failed`, never `Escalated`: the branch's author owns it.
///
/// With `gate_after_land` on and a merge into the land target, a trusted test map
/// (`job::map_is_trusted`) lets a cached `verify scope` stand in for the full gate; otherwise the
/// full gate runs and the result is `FullCovering`. While `gate_before_publish` is on, a branch that
/// changes the gate script cannot land: `run_gate` refuses to measure with a script the merge supplied.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn gate_the_merge(
    pool: Option<&sqlx::SqlitePool>,
    request_id: i64,
    project_id: &str,
    project_root: &Path,
    integration: &Path,
    timeout: Duration,
    scope_wait: Duration,
    land_target: Option<&str>,
    verify: Option<&std::sync::Arc<crate::verify::exec::Executor>>,
    steps_apply: bool,
) -> Result<MergeGate, Outcome> {
    gate_the_merge_into(
        pool,
        request_id,
        project_id,
        project_root,
        integration,
        timeout,
        scope_wait,
        land_target,
        verify,
        steps_apply,
        land_target,
        None,
        &MasterDelta::Unmoved,
    )
    .await
}

/// `gate_the_merge` with the branch the merge publishes to named: an integration step forces the
/// per-land gate only when that branch IS the release branch (the one nothing proves afterwards);
/// anywhere else the release branch's post-land gate measures the output instead.
#[allow(clippy::too_many_arguments)]
pub(super) async fn gate_the_merge_into(
    pool: Option<&sqlx::SqlitePool>,
    request_id: i64,
    project_id: &str,
    project_root: &Path,
    integration: &Path,
    timeout: Duration,
    scope_wait: Duration,
    land_target: Option<&str>,
    verify: Option<&std::sync::Arc<crate::verify::exec::Executor>>,
    steps_apply: bool,
    merge_target: Option<&str>,
    merge_source: Option<&str>,
    moved: &MasterDelta,
) -> Result<MergeGate, Outcome> {
    let refuse = |reason: String| Outcome::Failed {
        reason,
        exit_code: None,
        output_tail: String::new(),
    };

    let rules_path =
        crate::project::state::display_path(project_id, crate::project::state::AUTOPILOT_FILE);
    let rules = match crate::project::rules::autopilot(project_id) {
        Ok(rules) => rules,
        Err(error) => {
            return Err(refuse(format!(
                "the stored rules of this project could not be read, so whether this repository \
                 wants its merges measured is unknown and nothing was published: {error}"
            )));
        }
    };
    // An active integration step forces the gate: its output must never be published unmeasured.
    // Only a merge the steps actually apply to is forced; any other keeps `gate_before_publish`.
    let required = if steps_apply {
        // `merge_gate_required` drops the force once a release branch is set; a merge that
        // publishes straight to that branch has no later gate, so the force stays.
        rules.merge_gate_required()
            || (rules.release_branch().is_some() && rules.release_branch() == merge_target)
    } else {
        rules.gate_before_publish
    };
    if !required {
        return Ok(MergeGate::Skipped);
    }
    // A child merged into its tree area is measured by the area's one full gate, not here.
    if !steps_apply
        && let (Some(pool), Some(source), Some(target)) = (pool, merge_source, merge_target)
        && crate::tree_job::merges_child_into_area(pool, project_id, source, target).await
    {
        return Ok(MergeGate::Skipped);
    }
    let release = rules.release_branch().map(str::to_owned);
    let Some(command) = rules.gate_command else {
        return Err(refuse(format!(
            "{rules_path} asks for merges to be gated (or declares an integration step, which \
             forces the gate) and names no gate_command, so there is nothing to measure this \
             merge with and nothing was published"
        )));
    };

    let combine = rules.gate_after_land && land_target.is_some();
    // A tree's feature branch gets a whole gate later, so a merge into it may be measured by a
    // filtered scope. A land never is, and unproven is not intermediate.
    let intermediate = match (pool, land_target, merge_target) {
        (Some(pool), None, Some(target))
            if !crate::project::policy::is_release_branch(release.as_deref(), target) =>
        {
            crate::tree_job::is_intermediate_branch(pool, project_id, target).await
        }
        _ => false,
    };
    if (combine || intermediate)
        && let Some(executor) = verify
    {
        let tree = integration.to_path_buf();
        let root = project_root.to_path_buf();
        let trusted = tokio::task::spawn_blocking(move || {
            crate::execution::job::map_is_trusted(&tree, &root)
        })
        .await
        .unwrap_or(false);
        if !trusted {
            tracing::info!(
                vcs_request_id = request_id,
                "the merge carries no test map the project root vouches for (absent, invalid, or the map or a script its groups run differs from the root's copy); measuring with the full gate"
            );
        } else if let Some(pool) = pool
            && crate::verify::cover_for_merge(pool, project_id, integration).await
        {
            tracing::info!(
                vcs_request_id = request_id,
                "this exact tree already has a green scope verification from the merge's base; not measuring it again"
            );
            return Ok(MergeGate::Scope);
        } else if matches!(moved, MasterDelta::Wide) {
            tracing::info!(
                vcs_request_id = request_id,
                "master moved too far (or unreadably) since this branch was gated; measuring with the full gate"
            );
        } else {
            // A clean merge onto a moved master: the branch's own diff plus the files master changed
            // meanwhile, so what the new master commits broke in the branch's territory is measured.
            let extra: &[String] = match moved {
                MasterDelta::Files(files) => files,
                MasterDelta::Unmoved | MasterDelta::Wide => &[],
            };
            let caller = crate::verify::Caller::Merge(request_id);
            let (ticket, verdict) = if intermediate {
                crate::verify::gate_intermediate_scope_with_files(
                    executor,
                    caller,
                    integration,
                    scope_wait,
                    extra,
                )
                .await
            } else {
                crate::verify::gate_scope_with_files(
                    executor,
                    caller,
                    integration,
                    scope_wait,
                    extra,
                )
                .await
            };
            match verdict {
                crate::verify::ScopeVerdict::Measured(crate::gate::GateOutcome::Passed)
                // `NothingRan` also stands on a moved master: the planner selects no unit only when
                // no group claims a changed path and none is unclaimed (docs-only), and an unclaimed
                // path widens to every group instead, so the master delta cannot hide a failure.
                | crate::verify::ScopeVerdict::NothingRan => return Ok(MergeGate::Scope),
                crate::verify::ScopeVerdict::Measured(crate::gate::GateOutcome::Failed {
                    exit_code,
                    output,
                }) => {
                    // A leaf merged into its tree's feature branch may be red on exactly the tests
                    // it declared `red_expected`: that is the outcome it asked for, not a refusal.
                    // Any other target (the integrated tip) counts those tests as failures.
                    if let (Some(pool), Some(ticket), Some(source), Some(target)) =
                        (pool, ticket, merge_source, merge_target)
                        && let Some(note) =
                            crate::tree_job::merge_red_proof(pool, source, target, ticket).await
                    {
                        tracing::info!(vcs_request_id = request_id, %note, "merge gate red as declared");
                        return Ok(MergeGate::Scope);
                    }
                    // The land rule: reds the integration branch already has do not hold a merge
                    // into it. Never into the release branch, and never `FullCovering`: the landed
                    // commit is not green, so nothing may record it as such or promote it.
                    if let (Some(ticket), Some(target)) = (ticket, land_target)
                        && !crate::project::policy::is_release_branch(release.as_deref(), target)
                        && crate::verify::merge_base_proof::prove_landing(
                            executor,
                            ticket,
                            project_root,
                            integration,
                            target,
                            scope_wait,
                        )
                        .await
                    {
                        tracing::info!(
                            vcs_request_id = request_id,
                            ticket,
                            "merge gate red only on reds the integration branch already has; landing"
                        );
                        return Ok(MergeGate::Scope);
                    }
                    return Err(merge_gate_failed(exit_code, output));
                }
                crate::verify::ScopeVerdict::Measured(crate::gate::GateOutcome::Errored {
                    reason,
                }) => {
                    // "Not measured" is not "passed", but it is no reason to refuse either while
                    // the full gate can still measure the merge.
                    tracing::warn!(
                        vcs_request_id = request_id,
                        %reason,
                        "the merge's scope verification reached no verdict; measuring with the full gate instead"
                    );
                    if let Some(ticket) = ticket {
                        let why = "cancelled: the merge's scope verification reached no verdict, so the full gate measured the merge instead";
                        match crate::verify::cancel_queued_units(&executor.pool, ticket, why).await
                        {
                            Ok(cancelled) => tracing::info!(
                                vcs_request_id = request_id,
                                cancelled,
                                "cancelled the scope units still queued behind the full gate"
                            ),
                            Err(error) => tracing::warn!(
                                vcs_request_id = request_id,
                                %error,
                                "could not cancel the scope units still queued; they may run beside the full gate"
                            ),
                        }
                    }
                }
                crate::verify::ScopeVerdict::Unavailable => {}
            }
        }
    }

    let measured = crate::verify::runs::timed_gate(
        pool,
        crate::verify::runs::GateContext {
            project_id: Some(project_id),
            origin: crate::verify::runs::ORIGIN_MERGE,
            origin_id: Some(request_id),
            ordinal: None,
        },
        integration,
        project_root,
        &command,
        timeout,
    )
    .await;
    match measured {
        crate::gate::GateOutcome::Passed => Ok(if combine {
            MergeGate::FullCovering
        } else {
            MergeGate::Full
        }),
        crate::gate::GateOutcome::Failed { exit_code, output } => {
            Err(merge_gate_failed(exit_code, output))
        }
        crate::gate::GateOutcome::Errored { reason } => Err(refuse(format!(
            "the merge could not be measured, so nothing was published: {reason}"
        ))),
    }
}

/// A red gate on a merge. Says WHERE the failure lives, because the asker's first instinct will be
/// that their branch is fine - and it may well be. What was measured is the junction, which is a
/// tree neither side had ever built.
pub fn merge_gate_failed(exit_code: i32, output: String) -> Outcome {
    Outcome::Failed {
        reason: "the merge does not pass this project's gate, so nothing was published. What \
                 was measured is the two branches TOGETHER: each can be green on its own and \
                 still make a tree that is not."
            .to_owned(),
        exit_code: Some(exit_code),
        output_tail: output,
    }
}
