//! Daemon startup reconciliation and migration helpers.

use super::*;

/// The configured role controls shared-machine work, independently of development-instance mode.
pub(super) fn starts_channel_sidecar(
    is_primary_instance: bool,
    machine: &config::MachineConfig,
) -> bool {
    is_primary_instance && machine.role == config::MachineRole::Primary
}

/// Scheduled routine loops belong to the configured primary machine, not the development instance.
pub(super) fn runs_scheduled_routine(machine: &config::MachineConfig) -> bool {
    machine.role == config::MachineRole::Primary
}

/// The workflow library, with the built-in autopilot in it.
///
/// **Seeding failing does not stop the daemon**, and that is the whole of the error handling here.
/// A library that could not be written is a canvas with one fewer workflow on it; refusing to start
/// over it would take away email, chats, runs and the autopilot itself because a picture could not
/// be drawn. It is said out loud and then let go — the same shape [`crate::backup`] uses for a
/// restore that could not be applied.
///
/// A seed or a restore also leaves one feed line, so the person sees it where they look; failing
/// to write that line is logged and let go like the seed itself.
pub(super) async fn seeded_library(pool: &sqlx::SqlitePool) -> Option<std::path::PathBuf> {
    let root = workflows::library_root()?;
    match seed::seed(&root) {
        // The ordinary case, on every start after the first, and it says nothing.
        Ok(seed::Seeded::Unchanged) => {}
        Ok(seed::Seeded::Written) => {
            tracing::info!(
                name = seed::NAME,
                version = seed::VERSION,
                "seeded the built-in workflow"
            );
            seed_feed_line(
                pool,
                &format!(
                    "Installed the built-in workflow {}/{}",
                    seed::NAME,
                    seed::VERSION
                ),
            )
            .await;
        }
        // The one case a person needs told: their disk changed under a name that means one thing.
        Ok(seed::Seeded::Restored) => {
            tracing::warn!(
                name = seed::NAME,
                version = seed::VERSION,
                "the built-in workflow had been changed on disk and was restored; publish a new version \
                 to keep your own"
            );
            seed_feed_line(
                pool,
                &format!(
                    "The built-in workflow {}/{} had been changed on disk and was restored; publish a new version to keep your own",
                    seed::NAME,
                    seed::VERSION
                ),
            )
            .await;
        }
        Err(error) => {
            tracing::warn!(%error, "could not seed the built-in workflow; the library is short one")
        }
    }
    Some(root)
}

const WORKFLOW_SEEDED_KIND: &str = "workflow_seeded";

async fn seed_feed_line(pool: &sqlx::SqlitePool, summary: &str) {
    if let Err(error) =
        crate::feed::append(pool, None, WORKFLOW_SEEDED_KIND, summary, None, None).await
    {
        tracing::warn!(%error, "could not write the built-in workflow feed line");
    }
}

/// A startup step slower than this is logged as a warning.
const SLOW_STEP: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs one startup step and logs how long it took, so none is silent: `info` normally, `warn`
/// past [`SLOW_STEP`].
pub(super) async fn step<T>(name: &'static str, work: impl std::future::Future<Output = T>) -> T {
    let started = std::time::Instant::now();
    let output = work.await;
    let elapsed = started.elapsed();
    let elapsed_ms = elapsed.as_millis() as u64;
    if elapsed >= SLOW_STEP {
        tracing::warn!(step = name, elapsed_ms, "slow startup step");
    } else {
        tracing::info!(step = name, elapsed_ms, "startup step done");
    }
    output
}

pub(super) async fn reconcile_after_restart(pool: &sqlx::SqlitePool) {
    // Beside the run sweep and for the same reason: a row saying `running` against a process that
    // has not existed since the last restart would refuse every future click with "already
    // running". Best-effort — a project command left unsettled is a button that will not press, not
    // a daemon that must not start.
    match step(
        "project_commands",
        project::commands::reconcile_orphaned_commands(pool),
    )
    .await
    {
        Ok(0) => {}
        Ok(settled) => tracing::info!(
            settled,
            "settled project commands left running by a restart"
        ),
        Err(error) => tracing::warn!(%error, "could not settle project commands left running"),
    }

    let interrupted = step(
        "orphaned_runs",
        execution::runs::reconcile_orphaned_runs(pool),
    )
    .await
    .expect("failed to reconcile orphaned runs on startup");
    if interrupted > 0 {
        tracing::warn!(
            "reconciled {interrupted} run(s) left 'running' by a previous crash -> 'interrupted'"
        );
    }

    // A task caught mid-flight by a restart is `orphaned`, beside the
    // turns marked `interrupted` above. Best effort: a stale task row must not stop the daemon.
    match step("chat_tasks", chats::tasks::orphan_running(pool)).await {
        Ok(0) => {}
        Ok(orphaned) => tracing::warn!(
            orphaned,
            "chat tasks left running by a restart -> 'orphaned'"
        ),
        Err(error) => tracing::warn!(%error, "could not mark chat tasks left running"),
    }

    let stranded = step(
        "stranded_approvals",
        execution::runs::reconcile_stranded_approvals(pool),
    )
    .await
    .expect("failed to reconcile stranded approval pauses on startup");
    if stranded > 0 {
        tracing::warn!(
            "reconciled {stranded} run(s) left 'awaiting_approval' with no pending proposal -> 'interrupted'"
        );
    }

    // Chat asks are rows now (migration 0419): the writer is attached before anything can ask, and
    // the questions a restart interrupted stand again so `/waiting/count` still counts them. Best
    // effort — a daemon that cannot reload them must still start.
    crate::hooks::attach_ask_store(pool.clone());
    match step("chat_asks", crate::hooks::reload_pending_asks(pool)).await {
        Ok(0) => {}
        Ok(restored) => tracing::info!("{restored} chat ask(s) still waiting after the restart"),
        Err(error) => tracing::warn!(%error, "could not reload the pending chat asks at startup"),
    }

    // Spec A D14: heals rows a release or a job cancel left before `expire_for_run` existed, and
    // does not `expect` — unlike the two reconciliations above, a pending approval holds no slot,
    // so the daemon must not refuse to start over one.
    match step(
        "orphaned_approvals",
        proposals::expire_orphaned_approvals(pool),
    )
    .await
    {
        Ok(0) => {}
        Ok(expired) => tracing::warn!(
            "expired {expired} approval(s) whose run had already stopped (spec A D14)"
        ),
        Err(error) => tracing::warn!(%error, "could not expire orphaned approvals at startup"),
    }

    // After the run reconciliations, and for a reason worth stating: they mark every run left
    // `running` as `interrupted`, so by now no job has a live node under it — which means "has no
    // live run" is true of every job, including the ones that died in the gap between two nodes.
    // Those are exactly the recoverable ones, so the pass below discriminates on HEAD instead.
    match step(
        "orphaned_jobs",
        execution::job::reconcile_orphaned_jobs(pool),
    )
    .await
    {
        Ok(retired) if retired > 0 => {
            tracing::warn!(
                "retired {retired} job(s) whose repository moved while the daemon was down -> 'interrupted'"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "orphaned-job reconciliation failed"),
    }

    // After both owner reconciliations above, and that order is the whole correctness of this pass:
    // it frees a slot by asking whether its owner is still live, and before those two every dead
    // owner still reads live. Run earlier it would free nothing at all.
    match step(
        "orphaned_slots",
        execution::concurrency::reconcile_orphaned_slots(pool),
    )
    .await
    {
        Ok(freed) if freed > 0 => {
            tracing::warn!("freed {freed} concurrency slot(s) left held by a previous crash");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "orphaned concurrency slot sweep failed"),
    }

    // After the run and job reconciliations above: a task claim held by a run or job is judged by asking
    // whether that run or job is still live, and before those two every dead one still reads live.
    // Best effort, like the slot sweep: a claim left stale is a task shown as taken, not a daemon that
    // must not start (and a lapsed one counts as free everywhere through `is_live` anyway).
    match step(
        "task_claims",
        task_claims::store::reconcile_at_startup(pool, chrono::Utc::now()),
    )
    .await
    {
        Ok(()) => {}
        Err(error) => tracing::warn!(%error, "task claim reconciliation failed"),
    }

    // Neither fatal like the run reconciliations above nor mere hygiene like the worktree sweep
    // below: louder than the sweep, quieter than the panics.
    //
    // A verification unit left `running` was cut off by the restart, and the agent holding its ticket
    // is still waiting: put it back in the queue. One that keeps taking the daemon down gives up
    // after `verify::runs::MAX_INTERRUPTIONS` instead of looping.
    match step("verify_requeue", verify::runs::requeue_interrupted(pool)).await {
        Ok((requeued, given_up)) if requeued + given_up > 0 => tracing::warn!(
            "requeued {requeued} verification unit(s) interrupted by the restart (they wait their turn under the concurrent-unit cap); gave up on {given_up}"
        ),
        Ok(_) => {}
        Err(error) => tracing::error!(%error, "verification queue reconciliation failed"),
    }

    // A `vcs_requests` row left `running` holds its repository's only slot — the partial unique
    // index sees to that — so failing to clear it means no git operation for that project until
    // somebody notices. That is a jam, not untidiness, hence `error!`. But it is one pillar's queue:
    // refusing to boot mail, voice, calendar and runs over it would trade a stuck repository for a
    // stuck machine.
    match step(
        "vcs_interrupted",
        execution::vcs::reconcile_interrupted(pool),
    )
    .await
    {
        Ok(released) if released > 0 => {
            tracing::warn!(
                "reconciled {released} vcs request(s) left 'running' by a previous crash -> 'interrupted'"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::error!(
            %error,
            "vcs request reconciliation failed — a repository may stay queue-locked, and nothing retries before the next startup"
        ),
    }

    // After the run reconciliations, and that order is the whole of this pass's correctness: they
    // mark every run left `running` as `interrupted`, so by now no council has a live seat and
    // "still running" needs no further test to mean "abandoned". A council left that way is stuck
    // at a phase that will never advance, with nothing to advance it.
    match step("councils", council::reconcile(pool)).await {
        Ok(reconciled) if reconciled > 0 => {
            tracing::warn!(
                "reconciled {reconciled} council(s) left deliberating by a previous crash -> 'error'"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "council reconciliation failed"),
    }

    // After the run reconciliations above, so nothing from a previous life still counts as live.
    match step(
        "orphaned_worktrees",
        execution::worktree::reconcile_orphaned_worktrees(
            pool,
            execution::worktree::ORPHAN_MIN_AGE,
            execution::worktree::GC_BACKOFF,
        ),
    )
    .await
    {
        Ok(collected) if collected > 0 => {
            tracing::warn!("collected {collected} orphaned worktree director(ies) on startup");
        }
        Ok(_) => {}
        // Hygiene, not a prerequisite: a daemon that cannot tidy up must still start.
        Err(error) => tracing::warn!(%error, "orphaned-worktree reconciliation failed"),
    }

    // The throwaway checkouts of a resolution's parent gate that a previous daemon never removed.
    match step(
        "parent_gate_checkouts",
        resolver::sweep_parent_gate_checkouts(pool),
    )
    .await
    {
        Ok(removed) if removed > 0 => {
            tracing::warn!("removed {removed} leftover parent-gate checkout(s) on startup");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "parent-gate checkout sweep failed"),
    }
}

/// Gives every rostered project already wired the hooks this build wires. Primary only: a second
/// daemon may be an older build, and must not write its idea of the hooks over a project's settings.
/// Never stops the daemon: a project that cannot be refreshed keeps the hooks it has.
pub(super) async fn refresh_wired_hooks(pool: &sqlx::SqlitePool, is_primary: bool) {
    if !is_primary {
        return;
    }
    let projects = match governance::autopilot::rostered_projects(pool).await {
        Ok(projects) => projects,
        Err(error) => {
            tracing::warn!(%error, "could not list the projects to refresh their hooks");
            return;
        }
    };
    let refreshed = tokio::task::spawn_blocking(move || {
        for (project, root) in &projects {
            if let Err(error) = governance::autopilot::refresh_wired_hooks(root) {
                tracing::warn!(%project, %error, "could not refresh the project's hooks");
            }
        }
    })
    .await;
    if let Err(error) = refreshed {
        tracing::warn!(%error, "refreshing the projects' hooks did not finish");
    }
}

/// Re-arms the per-ticket watchers of verify wakes a previous daemon left `pending`: the tasks that
/// were waiting on those tickets died with it. After the verify executor is installed and started,
/// because the tickets themselves were requeued by `reconcile_after_restart` and finish only then.
pub(super) async fn rearm_verify_wakes(state: &AppState) {
    execution::runs::rearm_verify_wakes(state).await;
}

/// Installs the embedded agent packages under `~/.nucleos/agents` and registers their catalog rows.
///
/// Never stops the daemon: a package that cannot install is an agent that is unavailable, said out
/// loud here, while the others install.
pub(super) async fn install_agents(pool: &sqlx::SqlitePool, is_primary: bool) {
    let Some(root) = machine_config::root() else {
        return;
    };
    let home = root.join("agents");
    let report = agents::install::install_all(pool, &home).await;
    for error in &report.errors {
        tracing::warn!(package = %error.reference, "agent unavailable: {}", error.message);
    }
    if !report.installed.is_empty() {
        tracing::info!(
            installed = report.installed.len(),
            "installed agent packages"
        );
    }
    if !is_primary {
        return;
    }
    // The harness record lives at `<root>/agents/harness-claude.json`, so `~/.nucleos` is the data dir.
    match agents::harness::sync_installed(&home, &root) {
        Ok(report) => {
            for entry in &report.entries {
                use agents::harness::Outcome;
                if matches!(
                    entry.outcome,
                    Outcome::Edited | Outcome::EditedOrphan | Outcome::Collision
                ) {
                    tracing::warn!(
                        file = %entry.file, package = ?entry.package_ref, outcome = ?entry.outcome,
                        "agent harness file left untouched"
                    );
                }
            }
            tracing::info!("agent harness: {}", report.summary());
        }
        Err(error) => tracing::warn!(%error, "agent harness sync failed"),
    }
}

/// The local triage model's runner, or the reason it is switched off. A bad probe disables triage
/// and never stops the daemon.
pub(super) async fn local_triage_runner(
    models_config: &config::ModelsConfig,
) -> (
    Option<Arc<dyn execution::runner::CommandRunner>>,
    Option<String>,
) {
    if let Some(model) = models_config.local_triage_model.clone() {
        let local_runner = execution::runner::OllamaRunner::new(
            execution::runner::OLLAMA_BASE_URL.to_string(),
            model.clone(),
        );
        // Probed against the shared value; a window between the floor and it clamps the value
        // instead of refusing the model.
        let mut declared = capabilities::discover_ollama_as(
            &reqwest::Client::new(),
            execution::runner::OLLAMA_BASE_URL,
            &model,
            models::local_ctx::local_num_ctx(),
            "local model",
        )
        .await;
        models::local_ctx::clamp_local_num_ctx_to_probe(&mut declared.context);
        let missing = capabilities::missing_capabilities(
            &governance::triage::CAPABILITY_REQUIREMENT,
            &declared,
        );
        match capabilities::triage_posture(&missing) {
            capabilities::Posture::Unaffected => {
                tracing::info!(%model, "local triage model enabled");
                (Some(Arc::new(local_runner)), None)
            }
            capabilities::Posture::SwitchedOff(reason) => {
                // Local triage is optional at startup: a bad probe must not take down unrelated
                // daemon services, just as a failed autostart registration does not.
                tracing::warn!(%model, %reason, "local triage model disabled");
                (None, Some(reason))
            }
            // `triage_posture` only ever returns `Unaffected` or `SwitchedOff` today —
            // `Posture` is shared across three roles, so the compiler still requires this arm.
            // `nucleos-core` is a daemon the OS autostarts; panicking here over a local triage
            // model's posture would take down email, chats, runs and the scheduler along with
            // it, which is exactly what the comment above this match says a bad probe must not
            // do. Fail closed onto the same posture as `SwitchedOff`: triage refusing to run is
            // the privacy-preserving direction, the whole reason this role switches off rather
            // than falling back like the other two roles in `daemon_main`.
            other => {
                tracing::error!(
                    %model,
                    ?other,
                    "triage_posture returned an unexpected posture; disabling local triage"
                );
                let reason = format!("unexpected local-triage posture: {other:?}");
                (None, Some(reason))
            }
        }
    } else {
        (None, None)
    }
}

/// Resolves the configured local engine once and probes the local assistant model against it.
///
/// Returns the resolution, which the assistant factory must read too (two resolutions could
/// disagree about which engine is configured), and the model when the probe leaves the route on.
/// A refused engine disables the route rather than falling back to Ollama; a failed probe falls
/// back to the CLI rather than disabling, because a turn only reads the daemon's own state.
pub(super) async fn local_assistant(
    models_config: &config::ModelsConfig,
) -> (Option<config::ResolvedLocalEngine>, Option<String>) {
    let resolved_local_engine = match models_config.local_engine() {
        Ok(resolved) => Some(resolved),
        Err(refusal) => {
            // `error!` and not `warn!`: this is a line somebody WROTE that this daemon will not
            // honour, and the message names the key that repairs it.
            tracing::error!(
                reason = %refusal.message(),
                "the configured local engine is refused; chats marked local will refuse \
                 rather than answer"
            );
            None
        }
    };

    // Probed against this feature's own window, in the dialect the resolved engine names: a turn
    // accumulates its tool schemas and every result on each round, so it needs more room than a
    // single triage prompt.
    let local_model = match (
        models_config.local_assistant_model.clone(),
        resolved_local_engine.as_ref(),
    ) {
        (Some(model), Some(resolved)) => {
            // Probed against the shared value; only Ollama receives `num_ctx`, so only its window
            // may lower it (an OpenAI-compatible server's window must not).
            let mut declared = capabilities::discover_local_as(
                &reqwest::Client::new(),
                resolved.engine,
                &resolved.base_url,
                &model,
                models::local_ctx::local_num_ctx(),
                resolved.declared_context_tokens,
                "local assistant",
            )
            .await;
            if resolved.engine == config::LocalEngine::Ollama {
                models::local_ctx::clamp_local_num_ctx_to_probe(&mut declared.context);
            }
            let missing = capabilities::missing_capabilities(
                &models::local_agent::CAPABILITY_REQUIREMENT,
                &declared,
            );
            match capabilities::local_assistant_posture(&missing) {
                capabilities::Posture::Unaffected => {
                    tracing::info!(%model, "local assistant enabled for chat turns that ask for it");
                    Some(model)
                }
                capabilities::Posture::FellBackToCli(reason) => {
                    tracing::warn!(%model, %reason, "local assistant disabled; chat turns stay on the CLI");
                    None
                }
                // `Posture` is shared across three roles; treat an unexpected one as
                // FellBackToCli rather than panic — the CLI already exists as the fallback.
                other => {
                    tracing::error!(
                        %model,
                        ?other,
                        "local_assistant_posture returned an unexpected posture; falling back to the CLI"
                    );
                    None
                }
            }
        }
        // No model named, or an engine this daemon refused: nothing to probe, nothing to enable.
        _ => None,
    };

    (resolved_local_engine, local_model)
}
