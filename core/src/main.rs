mod background;
mod cli;
mod http;
// `route_index` moved up from `nucleos-core` on 2026-11-02: only `http` reads it.
mod route_index;
mod startup;
#[cfg(windows)]
mod supervisor;

// The file-reading guards under `core/tests/`. They only read files, so they run inside a unit-test
// binary rather than as integration tests (which made every `cargo test` build this executable a
// second time). They live in THIS crate's tests and not in `nucleos-core`'s because they read the
// sources of every crate (base, core, app and this binary): the gate narrows its crates to the ones
// a diff reaches, and this one is the only crate every core diff reaches, so an app- or daemon-only
// change still runs them. Their paths are computed from `core/`, two levels above this package.
#[cfg(test)]
#[path = "../tests/module_map.rs"]
mod module_map;

#[cfg(test)]
#[path = "../tests/file_size.rs"]
mod file_size;

// The phase-4 guards: no v1 Telegram plumbing left, shared routes still used.
#[cfg(test)]
#[path = "../tests/no_legacy_telegram.rs"]
mod no_legacy_telegram;

#[cfg(test)]
#[path = "../tests/routes_still_used.rs"]
mod routes_still_used;

// No engine named outside engines/adapters/ except a list that only shrinks (motor por contrato §6.9).
#[cfg(test)]
#[path = "../tests/engine_names.rs"]
mod engine_names;

// No two migrations share a number (a silent merge of two branches breaks every DB test).
#[cfg(test)]
#[path = "../tests/migration_numbers.rs"]
mod migration_numbers;

// memory.md and decisions.md are generated: no skill may tell an agent to edit them.
#[cfg(test)]
#[path = "../tests/context_files_are_generated.rs"]
mod context_files_are_generated;

use nucleos_app::*;
use nucleos_core::*;
// Both crates have a `channels`; the app's is the lib's plus ingest, media and commands, so name it
// explicitly or the two globs collide (this import also makes `crate::channels` in `http` resolve).
use nucleos_app::channels;
// The same for `map`: the library's holds only `intent`, the app's is the whole map.
use nucleos_app::map;

use auth::Token;
use state::AppState;
use std::sync::Arc;

// The argument helpers moved to `cli.rs` with the subcommands; only the tests below still name them.
#[cfg(test)]
use cli::*;
use startup::*;

const TOKEN_KEY: &str = "daemon-token";
/// The mailbox password (spec §3.4). An app password, in Credential Manager rather than in
/// `~/.nucleos/email.yaml`, so the one secret the pillar needs never sits in a file next to the config.
const EMAIL_PASSWORD_KEY: &str = "email-imap-password";
/// The web search provider's API key, in Credential Manager like every other secret — no key on
/// disk, and in particular not in `~/.nucleos/web.yaml`, which is plain text anybody may open.
const WEB_SEARCH_KEY: &str = "web-search-api-key";
/// OpenRouter's own API key, in Credential Manager for the same reason every secret above is: it
/// never sits in `~/.nucleos/nucleos-models.yaml`, which only ever names the model
/// (`hosted_assistant_model`) and is plain text anybody may open.
/// `models::openai_compatible::OpenAiCompatibleChat::new` refuses outright when this comes back `None` —
/// see its own doc comment for why that refusal happens before any request leaves the machine
/// rather than after a 401 comes back.
const OPENROUTER_KEY: &str = "openrouter-api-key";
/// The Gemini API key, in Credential Manager like OpenRouter's. The name lives in `engines` because
/// the engine row's gate reads the same credential from the library crate.
const GEMINI_KEY: &str = nucleos_core::engines::GEMINI_KEY;

/// The configured role controls shared-machine work, independently of development-instance mode.
fn starts_channel_sidecar(is_primary_instance: bool, machine: &config::MachineConfig) -> bool {
    is_primary_instance && machine.role == config::MachineRole::Primary
}

/// Scheduled routine loops belong to the configured primary machine, not the development instance.
fn runs_scheduled_routine(machine: &config::MachineConfig) -> bool {
    machine.role == config::MachineRole::Primary
}

/// A machine-scoped document from the settings snapshot, or its default when none is stored.
fn machine_doc<T: settings::Document + Default>() -> T {
    (*settings::get::<T>(&settings::Scope::Machine)).clone()
}

fn main() -> std::process::ExitCode {
    // Before anything spawns: reads the supervised marker and keeps it out of every child's
    // environment (`relaunch::take_supervised_marker`). This must happen before Tokio creates
    // worker threads because environment mutation is process-global.
    relaunch::take_supervised_marker();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build the Tokio runtime")
        .block_on(daemon_main())
}

async fn daemon_main() -> std::process::ExitCode {
    http::remember_home();
    // The relauncher a restarted daemon spawns (`relaunch.rs`): first, because it must start
    // nothing but the daemon it relaunches.
    if let Some(code) = relaunch::dispatch(&std::env::args_os().collect::<Vec<_>>()) {
        std::process::exit(code);
    }
    if cli::run_subcommand().await {
        return std::process::ExitCode::SUCCESS;
    }

    // The offline recovery commands (`--settings-reset`, `--settings-rollback`) are answered here and exit: they
    // must not start a daemon, take the instance lock or open a port. See `settings_cli::dispatch`.
    if let Some(code) = settings_cli::dispatch(&std::env::args().collect::<Vec<_>>()).await {
        std::process::exit(code);
    }

    // The logon task's mode: launch this same exe as the daemon and relaunch it after a failure. After
    // the subcommands above, so `--version --supervise` still only answers. Off Windows the flag is
    // ignored and this process is the daemon itself: no other autostart backend passes it.
    #[cfg(windows)]
    if supervise::wants_supervisor(&std::env::args().collect::<Vec<_>>()) {
        std::process::exit(supervisor::run().await);
    }

    let default_dir =
        data_dir::default_data_dir().expect("could not resolve local app data directory");

    // Whether this process is the machine's daemon or a second one somebody is testing with, and
    // where its database and logs go. Resolved HERE, before the first thing that acts on either,
    // because everything below reads the answer and nothing below may reach for the environment
    // again — two readers of one variable is how a daemon ends up binding one port and telling its
    // own tools to call back on another.
    //
    // The reason this exists at all: the port and the data directory were literals, so exercising
    // a change end to end meant running the new build against the live database, on the live port,
    // after stopping whatever was already serving. That is the one experiment nobody can undo.
    let port_override = std::env::var(daemon_client::PORT_VAR).ok();
    let data_dir_override = std::env::var(daemon_client::DATA_DIR_VAR).ok();
    let is_primary =
        daemon_client::is_primary(port_override.as_deref(), data_dir_override.as_deref());
    let data_dir = data_dir::data_dir_from(data_dir_override.as_deref(), &default_dir);
    if !is_primary {
        eprintln!(
            "nucleos-core: secondary instance — data in {}, no autostart, no sidecars",
            data_dir.display()
        );
    }

    let log_dir = data_dir.join("logs");
    let _log_guard = logging::init(&log_dir);
    // The executable a swap replaced waits here to be deleted; a supervisor still running from it
    // keeps it locked, and then it goes at a later start.
    if let Ok(exe) = std::env::current_exe()
        && let Err(error) = relaunch::clean_old(&exe)
    {
        tracing::info!(%error, "could not remove the replaced executable yet");
    }

    // Something that answers on a taken port must make this process leave before it touches
    // anything: the startup below marks the live runs of whoever owns the port as `interrupted`,
    // applies a pending restore and compacts the database. The probe only proves that something
    // accepts connections. The bind further down stays as the last word.
    if settings_cli::daemon_answers_on(daemon_client::port(), settings_cli::PROBE_WAIT).await {
        let sentence = format!(
            "nucleos-core: something already answers on 127.0.0.1:{}; leaving without touching its data",
            daemon_client::port()
        );
        tracing::error!("{sentence}");
        eprintln!("{sentence}");
        drop(_log_guard); // flush the line above before `exit` skips destructors
        std::process::exit(supervise::EXIT_PORT_BUSY);
    }

    // Only the machine's daemon claims the logon entry. `ensure_registered` overwrites it (on
    // Windows with `schtasks /F`), so a secondary doing this would point the autostart at whatever
    // build is under test — typically one inside a worktree that is about to be deleted, leaving a
    // task that runs nothing.
    if is_primary {
        match std::env::current_exe() {
            Ok(exe_path) => {
                if let Err(e) = autostart::ensure_registered(&exe_path) {
                    tracing::warn!("failed to register the daemon's autostart entry: {e}");
                }
            }
            Err(e) => {
                tracing::warn!("failed to resolve current exe path for autostart registration: {e}")
            }
        }
    }

    let db_path = data_dir::db_path(&data_dir);
    match backup::apply_pending_restore(&db_path).await {
        Ok(Some(applied)) => tracing::warn!(
            "applied pending database restore from {}; safety backup at {}",
            applied.restored_from,
            applied.safety_backup.display()
        ),
        Ok(None) => tracing::info!("no pending database restore to apply"),
        Err(e) => tracing::error!(
            "failed to apply pending database restore; continuing startup and retrying next start: {e}"
        ),
    }
    // After the restore (which may replace the file) and before the pool opens (nothing else holds
    // the file). Only an instance that owns its database applies it: the machine's daemon, or a
    // secondary started with a data directory of its own. A secondary on the default data directory
    // (port override only) shares the primary's file and leaves the marker for the primary's next
    // start. A second unconfigured process on the same directory could still race, and SQLite's
    // locks keep the file safe; no exclusive lock is taken here.
    let owns_database = is_primary
        || data_dir_override
            .as_deref()
            .is_some_and(|dir| !dir.is_empty());
    if owns_database {
        match backup::apply_pending_compaction(&db_path, health::available_space).await {
            Ok(Some(compacted)) => tracing::warn!(
                "compacted the database from {} to {} bytes; safety copy at {}",
                compacted.before_bytes,
                compacted.after_bytes,
                compacted.safety_backup.display()
            ),
            Ok(None) => tracing::info!("no database compaction to apply"),
            // `VACUUM` ran and the request is gone: nothing is retried, the owner has to act.
            Err(e @ backup::BackupError::CompactionUnverified { .. }) => tracing::error!(
                "database compaction finished but the result failed verification; continuing startup, not retrying: {e}"
            ),
            Err(e) => tracing::error!(
                "failed to compact the database; continuing startup and retrying next start: {e}"
            ),
        }
    }
    let pool = storage::open(&db_path)
        .await
        .expect("failed to open local database");
    tracing::info!("nucleos-core database ready at {}", db_path.display());
    // The machine id must exist before any work: creating it stamps the rows written before it, and
    // the insert triggers read it for every later row of the replicated tables.
    machine_id::get_or_create(&pool)
        .await
        .expect("failed to create the machine id");
    // Devtime ingest writes in long chunks; on a pool of its own it queues on its one connection
    // instead of pinning the shared pool's, which hooks need within their budget.
    let devtime_pool = match storage::open_background(&db_path).await {
        Ok(background) => background,
        Err(error) => {
            tracing::warn!(
                %error,
                "devtime: could not open the background pool; ingest shares the main pool"
            );
            pool.clone()
        }
    };

    // The verify executor's and the quota history's writes queue on one connection of their own, so
    // a burst of them cannot starve the runs and trees reading through the shared pool.
    match storage::open_background(&db_path).await {
        Ok(writes) => write_pool::install(writes),
        Err(error) => tracing::warn!(
            %error,
            "could not open the write queue; verify and quota writes share the main pool"
        ),
    }

    startup::reconcile_after_restart(&pool).await;
    // After the runs were reconciled and before the server or any loop can call `launch`: it clears
    // the empty launch reservations of unfinished tree jobs. It relaunches below, after AppState exists.
    // The result is kept for `open::relaunch_resumed`, which needs an `AppState` and so runs below.
    let resumed_trees = match tree_job::store::resume_all(&pool).await {
        Ok(resumed) => {
            tracing::info!(
                jobs = resumed.jobs.len(),
                failed_nodes = resumed.failed_nodes.len(),
                cleared_launches = resumed.cleared_launches.len(),
                "resumed tree jobs"
            );
            Some(resumed)
        }
        Err(error) => {
            tracing::error!(%error, "could not resume tree jobs; continuing startup");
            None
        }
    };
    // Decisions orphaned while the daemon was down (tree ended, branch moved on) close now.
    tree_job::obsolete::sweep_logged(&pool).await;
    // Projects wired by an older daemon keep its hook script and its timeout until rewritten.
    match governance::autopilot::rewire_wired_projects(&pool).await {
        Ok(count) => tracing::info!("rewired the classifier hook in {count} project(s)"),
        Err(error) => tracing::warn!("could not rewire the wired projects: {error}"),
    }
    startup::install_agents(&pool, is_primary).await;
    startup::refresh_wired_hooks(&pool, is_primary).await;

    // Before anything can launch a Claude run, so the first run's credential is already watched.
    execution::runner::watch_claude_auth(pool.clone());

    let token_value = match secrets::daemon_token(
        secrets::load_secret(TOKEN_KEY),
        // Only a FIRST start mints: a token already in the store is returned as it is, prefixed or
        // not, so the shell, the telegram sidecar and every hook holding it keep working.
        || auth::mint_secret("ctl"),
        |fresh| secrets::store_secret(TOKEN_KEY, fresh),
    ) {
        Ok(token) => token,
        Err(sentence) => {
            // Said on stderr as well as in the log: whoever launched a daemon that refuses to
            // start is the one person who can fix the store, and may not be reading the log.
            tracing::error!("{sentence}");
            eprintln!("{sentence}");
            // Its own code, not 1: 1 is what `taskkill /F` leaves, and the supervisor must restart
            // this (the store may be unlocked a minute later) but not a deliberate stop.
            std::process::exit(supervise::EXIT_CREDENTIAL_STORE);
        }
    };
    tracing::info!("nucleos-core token loaded from the system credential store");

    // This machine's settings live in the database. `machine_config::root()` (`~/.nucleos/`) is
    // still where the one-time import finds the old YAML files and where the files not yet moved
    // are read; `None` (no home directory) means no import, and each pillar starts on its defaults.
    let machine_config_root = machine_config::root();
    if machine_config_root.is_none() {
        tracing::warn!(
            "no home directory, so {} cannot be read; nothing is imported and every pillar starts on its defaults",
            machine_config::ROOT_DISPLAY
        );
    }
    let mut devtime_readable = false;
    match settings::init(&pool).await {
        Ok(handle) => {
            let outcome =
                settings::import::run(&pool, &handle, machine_config_root.as_deref(), is_primary)
                    .await;
            if !outcome.imported.is_empty() || !outcome.refused.is_empty() {
                tracing::info!(
                    imported = outcome.imported.len(),
                    refused = outcome.refused.len(),
                    "settings import finished"
                );
            }
            devtime_readable = !handle
                .snapshot()
                .is_unreadable(&settings::Scope::Machine, "devtime");
            for unreadable in handle.snapshot().unreadable() {
                tracing::warn!(
                    document = %unreadable.name,
                    scope = %unreadable.scope,
                    reason = %unreadable.reason,
                    "a stored settings document is unreadable; it runs on its defaults until it is replaced"
                );
            }
        }
        Err(error) => tracing::error!(
            %error,
            "could not read the settings tables, so every pillar starts on its defaults and nothing was imported"
        ),
    }
    // Still a file: the remote pairing is not a settings document.
    let machine_file = |file: &str| machine_config_root.as_ref().map(|root| root.join(file));

    let machine_config: config::MachineConfig = machine_doc();
    let models_config: config::ModelsConfig = machine_doc();
    models::local_ctx::init_local_num_ctx(models_config.ollama_num_ctx_declaration());
    // Every distinct local Ollama model is probed here, once, so the shared value is final before
    // any feature reads it; the per-feature probes below only decide their own posture.
    capabilities::probe_shared_num_ctx(&models_config).await;
    // The owner's saved choice (Settings) wins over the file, which is the default of an untouched
    // install; `embed::install` is called again by the settings door when the choice changes.
    embed::install(Arc::new(embed::OllamaEmbedder::new(
        execution::runner::OLLAMA_BASE_URL.to_string(),
        embed::model::effective(&pool, &models_config.embedding_model).await,
    )));
    let (triage_runner, local_triage_disabled): (
        Option<Arc<dyn execution::runner::CommandRunner>>,
        Option<String>,
    ) = if let Some(model) = models_config.local_triage_model.clone() {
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
            // than falling back like the other two roles below.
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
    };

    let email_config_found =
        settings::get_opt::<config::EmailConfig>(&settings::Scope::Machine).is_some();
    let email_config: config::EmailConfig = machine_doc();
    // Built whether or not the pillar is enabled: it is two small files, and having it always in a
    // known state means enabling email later is a config edit rather than a fresh directory.
    let triage_sandbox = default_dir.join("triage-sandbox");
    if let Err(error) = governance::triage::ensure_sandbox(&triage_sandbox) {
        tracing::warn!(%error, "could not build the triage sandbox — the email pillar will stay off");
    }

    // The folder a person arranges their files in — uploads of their own, the mail they filed, and
    // now a workspace per team run. Created whether or not the email pillar is enabled, for the same
    // reason as the sandbox: a directory that always exists is one less thing to go wrong the day
    // email is switched on, and this one is reachable from its own tab with the pillar off. `None`
    // means every route under it refuses, which is the right answer when it could not be made.
    let files_root = match files::ensure_root(&default_dir) {
        Ok(root) => Some(root),
        Err(error) => {
            tracing::warn!(%error, "could not create the files folder — the Files tab will be unavailable");
            None
        }
    };
    // Where a delete from that folder goes instead of being destroyed — beside the root and never
    // in it (`files::trash_for`). The retention sweep runs here once, off the startup path because
    // an expired folder can be a large tree, and again on every delete; nothing else keeps a timer
    // for it. `None` means a delete refuses rather than removing for good.
    let files_trash = match files::ensure_trash(&default_dir) {
        Ok(trash) => {
            let sweep = trash.clone();
            tokio::task::spawn_blocking(move || {
                match files::purge(&sweep, files::TRASH_RETENTION) {
                    Ok(0) => {}
                    Ok(removed) => {
                        tracing::info!(removed, "cleared expired entries from the files trash")
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not clear expired entries from the files trash")
                    }
                }
            });
            Some(trash)
        }
        Err(error) => {
            tracing::warn!(%error, "could not create the files trash — deleting from the Files tab will be unavailable");
            None
        }
    };

    let voice_config: config::VoiceConfig = machine_doc();
    let calendar_config: config::CalendarConfig = machine_doc();
    // Startup copy: ingestion keeps it for the run; the findings routes read the snapshot per request.
    let devtime_config: config::DevtimeConfig = machine_doc();
    let verify_config: config::VerifyConfig = machine_doc();
    let keep_awake_config: config::KeepAwakeConfig = machine_doc();
    let background_config: config::BackgroundConfig = machine_doc();
    // Read once for the run, like the rest: the reaper consults it for every kept process.
    assistant::set_background_silence(background_config.background_silence_hours);
    let web_config: config::WebConfig = machine_doc();
    let remote_config = machine_file(remote::REMOTE_FILE)
        .as_deref()
        .map(remote::RemoteConfig::load)
        .unwrap_or_default();
    let browser_config: config::BrowserConfig = machine_doc();
    // Two facts come off the one document: what it SAYS, and whether it EXISTS at all. The second
    // is the pillar's opt-in — see `GithubRuntime::configured` — because
    // `GithubConfig::default().enabled` is true.
    let github_configured =
        settings::get_opt::<config::GithubConfig>(&settings::Scope::Machine).is_some();
    let github_config: config::GithubConfig = machine_doc();
    // Resolved here and carried on the runtime, so the daemon and the health probe can never end up
    // asking about two different programs — the mistake `cli_probe` names when it says to use "the
    // resolved path, not the configured name".
    let github_binary = std::env::var("NUCLEOS_GH_BIN").unwrap_or_else(|_| "gh".to_owned());
    // The web sidecar's own shared secret, minted per boot and never persisted.
    //
    // NOT the control token, and not for the reason the email sidecar has its own: this traffic
    // only ever flows daemon → sidecar, so the sidecar has nothing to authenticate itself FOR. It
    // needs a secret solely to refuse anything else on the machine that can open a socket. A
    // per-boot random value is therefore strictly better than a long-lived one — there is nothing
    // to leak and nothing to rotate.
    let web_sidecar_token = auth::mint_secret("web");
    // The browser sidecar's, minted the same way and for the same reason. It matters more here: the
    // process it authenticates drives browsers holding the owner's logged-in profiles, so a secret
    // that leaked would hand those sessions to anything on the machine that can open a socket.
    let browser_sidecar_token = auth::mint_secret("browser");
    // The quota sidecar's, the same way again. Nothing of the owner's travels on this connection in
    // either direction — the request is empty and the answer is a handful of percentages — so this
    // secret exists only to keep anything else on the machine from asking the daemon's sidecar how
    // much of the owner's limit is gone.
    let quota_sidecar_token = auth::mint_secret("quota");
    // Cleanup is armed SEPARATELY from transcription, and a failed probe costs only the tidying up.
    //
    // That asymmetry is deliberate. Local triage refuses to run at all when its probe fails, because
    // there the alternative is sending mail bodies off-machine. Here the fallback is a raw transcript
    // that never leaves the laptop, so the same failure should cost the polish and not the dictation —
    // exactly what `integrations::voice::clean_up` does at runtime, decided once here at startup.
    let voice_cleanup_model = match models_config.voice_cleanup_model.clone() {
        Some(model) if voice_config.armed() => {
            // Probed against the shared value; a window between the floor and it clamps the value.
            let mut declared = capabilities::discover_ollama_as(
                &reqwest::Client::new(),
                execution::runner::OLLAMA_BASE_URL,
                &model,
                models::local_ctx::local_num_ctx(),
                "voice cleanup",
            )
            .await;
            models::local_ctx::clamp_local_num_ctx_to_probe(&mut declared.context);
            let missing = capabilities::missing_capabilities(
                &integrations::voice::CAPABILITY_REQUIREMENT,
                &declared,
            );
            // voice_posture reuses execution::runner::local_triage_decision's own wording for a context gap —
            // a pure mapping from a context-probe result to an operator-readable reason, and every
            // message it produces talks about "the local model" rather than about mail. A second
            // copy would drift from this one.
            match capabilities::voice_posture(&missing) {
                capabilities::Posture::Unaffected => {
                    tracing::info!(%model, "voice cleanup model enabled");
                    Some(model)
                }
                capabilities::Posture::Degraded(reason) => {
                    tracing::warn!(%model, %reason, "voice cleanup disabled; transcripts will be delivered raw");
                    None
                }
                // voice_posture only ever returns Unaffected or Degraded today, for the same
                // reason the local-triage match above keeps this arm despite it: `Posture` is
                // shared across three roles. Treat an unexpected posture as Degraded rather than
                // panic — cleanup is an enhancement, and a bad probe here must cost only the
                // polish, never take the daemon down with it.
                other => {
                    tracing::error!(
                        %model,
                        ?other,
                        "voice_posture returned an unexpected posture; disabling voice cleanup"
                    );
                    None
                }
            }
        }
        _ => None,
    };
    if voice_config.armed() {
        tracing::info!("voice pillar armed");
    }

    // Which agent CLI answers a run. Ship-dark like the local triage model above: an absent or
    // unrecognised name keeps the proven Claude path, so the second runner is reachable only once an
    // operator has asked for it by name. An unrecognised name warns rather than fails startup, for
    // the same reason a bad local-model probe does — a typo in one config key must not take down
    // every unrelated daemon service.
    let primary_runner =
        engines::runner_for_primary(models_config.primary_runner.as_deref(), &models_config);
    // The llm-router as an adviser. Off unless the stored `router` document turns it on, and off
    // hands back the very runner built above. The health row reads the same document, so the two
    // never disagree.
    let primary_runner = models::route_advice::front(
        primary_runner,
        &models_config,
        models::route_advice::current_config(),
    );

    // The email sidecar's own key, minted before `AppState` exists rather than beside the spawn.
    //
    // It moved here because two things now need it: the sidecar, which is handed it in its
    // environment, and `POST /email/send`, which must present the SIDECAR's key to the sidecar and
    // never the control token. Minting it twice would produce two keys and rotate the live one out
    // from under a running process (`INSERT OR REPLACE`), so it is minted once and read from
    // `state.email` by both. Gated on `enabled` so a daemon with the pillar off writes no key it
    // will never use, and a failure here is not fatal: it leaves the sidecar unstarted and the send
    // route answering 503, which is the same "off rather than half-on" posture as the rest.
    let email_sidecar_token = if email_config.enabled {
        match auth::mint_service_token(&pool, auth::Service::Email).await {
            Ok(token) => Some(token),
            Err(error) => {
                tracing::error!(
                    %error,
                    "could not mint the email sidecar's token — the sidecar will not start"
                );
                None
            }
        }
    } else {
        None
    };

    // WHICH local server answers a local turn, and whether the local route may run at all, read
    // from the file ONCE, here — above BOTH of its readers: the capability probe immediately below
    // and the assistant factory further down. One resolution and not two is the whole point. A
    // probe that picked its own dialect and a factory that read the file again could disagree about
    // which engine is configured, and the way that disagreement shows up is the local assistant
    // being reported disabled while the server the operator named answers perfectly — so both are
    // handed the same `ResolvedLocalEngine` and cannot disagree.
    //
    // A refusal — an engine name this daemon does not serve, `openai_compatible` with no address, an address
    // off this machine — DISABLES the route rather than falling back to Ollama. That fallback is
    // the worst outcome available: the operator named a server, was told nothing, and their turns
    // went somewhere else. `local_model: None` is how this crate already says "route off" —
    // `assistants::serves(Brain::Local)` refuses `RouteNotConfigured`, which `http.rs` renders as
    // `assistant::NO_LOCAL_MODEL` — so no new refusal variant is needed to say it here.
    let resolved_local_engine = match models_config.local_engine() {
        Ok(resolved) => Some(resolved),
        Err(refusal) => {
            // `error!` and not `warn!`, unlike the hosted half-setup lines below: those describe a
            // setup somebody has not finished, while this one is a line somebody WROTE that this
            // daemon will not honour, and the message names the key that repairs it.
            tracing::error!(
                reason = %refusal.message(),
                "the configured local engine is refused; chats marked local will refuse \
                 rather than answer"
            );
            None
        }
    };

    // The model that answers a chat turn asking to be answered on this machine — resolved here to
    // an `Option<String>` (was, before the assistant factory, a whole `LocalAssistant` built once)
    // and handed to `assistants::ConfiguredAssistants` below, which builds the assistant per turn.
    //
    // Probed against this feature's own window, in whichever dialect the engine resolved above
    // names: a turn accumulates its tool schemas and every result on each round, so it needs more
    // room than a single triage prompt and the probe has to say so, or a local server silently
    // truncates the middle of a conversation. Local triage and voice cleanup above still probe
    // Ollama directly — they are different roles on a different config key, and moving them is
    // not this change.
    //
    // A failed probe falls back rather than disabling, which is the opposite of local triage and for
    // a reason worth stating: triage refuses because the alternative is mail bodies leaving the
    // machine, while this turn reads only the daemon's own state, so the fallback is what already
    // happens today. Warning and carrying on is right here and would be wrong there.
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
                // local_assistant_posture only ever returns Unaffected or FellBackToCli today,
                // for the same reason the two matches above keep this arm despite it: `Posture`
                // is shared across three roles. Treat an unexpected posture as FellBackToCli
                // rather than panic — the cloud CLI already exists as this role's fallback, so
                // failing closed here costs nothing this feature does not already accept
                // elsewhere.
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
        // No model named, or an engine this daemon refused: either way there is nothing to probe
        // and nothing to enable, and the refusal was already said out loud where it was read.
        _ => None,
    };

    // The hosted model (and key) that answer a chat turn asking to be answered over OpenRouter —
    // `local_model`'s sibling and the same ship-dark posture: a daemon that has configured neither
    // `hosted_assistant_model` nor an OpenRouter key behaves exactly as one that has never heard of
    // this feature, silently, the same way `local_model` above stays `None` when
    // `local_assistant_model` alone is absent.
    //
    // No probe, unlike `local_model`: that probe exists because Ollama silently truncates a prompt
    // that does not fit its context window, and this daemon is the one that has to know the window
    // before it happens. OpenRouter states each model's window in its own catalogue and this call
    // never claims one of its own, so there is nothing here for a probe to catch.
    let (hosted_model, hosted_key) = match (
        models_config.hosted_assistant_model.clone(),
        secrets::load_secret(OPENROUTER_KEY),
    ) {
        (Some(model), Ok(Some(key))) => {
            tracing::info!(%model, "hosted assistant enabled for chat turns marked openrouter");
            (Some(model), Some(key))
        }
        // A model named but no key stored: an operator part-way through turning this on. Worth a
        // line, unlike the fully-unconfigured case below, because there is now a `chats` row this
        // CAN reach (`assistant::NO_HOSTED_MODEL`) and somebody watching the log should know why it
        // refuses.
        (Some(model), Ok(None)) => {
            tracing::info!(
                %model,
                "hosted_assistant_model is configured but no OpenRouter key is stored; \
                 OpenRouter models will refuse rather than answer"
            );
            (Some(model), None)
        }
        (Some(model), Err(error)) => {
            tracing::warn!(
                %model,
                %error,
                "could not read the OpenRouter key from the system credential store; \
                 chats marked openrouter will refuse rather than answer"
            );
            (Some(model), None)
        }
        // A key stored with no model named: the other half of an unfinished setup, and just as
        // worth a line — otherwise the only sign anything is wrong is a refusal nobody can explain.
        (None, Ok(Some(key))) => {
            tracing::info!(
                "an OpenRouter key is stored but hosted_assistant_model is not configured; \
                 chats marked openrouter will refuse rather than answer"
            );
            (None, Some(key))
        }
        // Neither configured: the ship-dark default, and silent for the same reason
        // `local_model`'s own equivalent arm is — an untouched install must look exactly like
        // one that predates this feature.
        (None, Ok(None)) => (None, None),
        (None, Err(_)) => (None, None),
    };

    // The Google key for `gemini-api/` picks. Independent of the OpenRouter match above: a
    // Google-key-only install must still serve them. Read ONCE here, as the OpenRouter key is; the
    // fact is published for the engine row's gate, so a key stored later needs a restart. Never
    // logged: a store read error is reported by kind only, with neither the error text (a
    // credential-store error may carry bytes of the value) nor the key.
    let gemini_read = secrets::load_secret(GEMINI_KEY);
    nucleos_core::engines::publish_gemini_key(nucleos_core::engines::gemini_key_present(
        &gemini_read,
    ));
    if gemini_read.is_err() {
        tracing::warn!(
            kind = "credential_store_read_error",
            "could not read the Gemini API key from the system credential store; \
             gemini-api picks will refuse rather than answer"
        );
    }
    let gemini_key = gemini_read
        .ok()
        .flatten()
        .filter(|key| !key.trim().is_empty());

    // Model discovery keys: the credential store first, the environment second. Only whether each
    // is present is ever logged. A key stored while the daemon runs takes effect after a restart.
    {
        let key = |name: &str, env: &str| {
            secrets::load_secret(name)
                .ok()
                .flatten()
                .or_else(|| std::env::var(env).ok())
                .filter(|k| !k.trim().is_empty())
        };
        let keys = models::model_catalog::Keys {
            anthropic: key("anthropic-api-key", "ANTHROPIC_API_KEY"),
            openai: key("openai-api-key", "OPENAI_API_KEY"),
        };
        tracing::info!(
            anthropic = keys.anthropic.is_some(),
            openai = keys.openai.is_some(),
            "model discovery keys"
        );
        models::model_catalog::install_keys(keys);
        // Without a key a vendor is still discovered: Codex from the CLI's own cache, Anthropic
        // from the public models.dev catalogue. A newly shipped model shows without a code edit.
        models::model_catalog::enable_keyless();
        // Warm the snapshot off the request path: the first picker open then finds it ready.
        tokio::spawn(async {
            models::model_catalog::current().await;
        });
    }

    // Read after the local model has been probed, because whether a `kind: local` seat is runnable
    // is not something a config file can assert — startup PROVES it, and a roster naming a local
    // seat this daemon cannot answer with is refused rather than quietly re-routed to the cloud.
    let council_config = config::runnable_council(
        settings::get_opt::<config::CouncilConfig>(&settings::Scope::Machine),
        local_model.is_some(),
    );
    // Minted only when there is a council to use it, and never the control token: a seat is an
    // agent CLI deciding what to call next, and `auth::COUNCIL_ROUTES` is what it can reach. A
    // failure to mint leaves `None`, and `council::start` refuses — a seat with a key that
    // authenticates nothing is a council that costs money to answer badly.
    let council_token = match council_config.as_ref() {
        Some(_) => match auth::mint_service_token(&pool, auth::Service::Council).await {
            Ok(token) => Some(token),
            Err(error) => {
                tracing::error!(%error, "could not mint the council's key; the council stays off");
                None
            }
        },
        None => None,
    };

    // The factory reads the SAME resolution the probe above read — resolved once, beside the probe,
    // and destructured here. Reading `local_engine()` a second time would be a second decision, and
    // two decisions about which engine is configured are two decisions that can disagree; this pair
    // cannot, because there is only one of it.
    let (local_model, local_base_url, local_engine, local_context_tokens) =
        match resolved_local_engine {
            Some(resolved) => (
                local_model,
                resolved.base_url,
                resolved.engine,
                resolved.declared_context_tokens,
            ),
            // Inert values beside a `local_model` of `None`: with the route off, nothing ever
            // reads the address or the engine. Today's constant and today's engine, so that if
            // anything ever does read them it reads the daemon's own default rather than half of
            // the configuration that was just refused. `local_model` is stated `None` here rather
            // than left to the probe having skipped: the route being off is what the factory is
            // handed, never something it has to infer from a branch it cannot see.
            None => (
                None,
                execution::runner::OLLAMA_BASE_URL.to_string(),
                config::LocalEngine::Ollama,
                None,
            ),
        };
    // The window a local chat reports: the shared Ollama `num_ctx`, or what the OpenAI-compatible
    // engine declares.
    models::local_ctx::init_local_engine_window(
        local_engine == config::LocalEngine::OpenAiCompatible,
        local_context_tokens,
    );

    // Assembles the assistant that answers a turn from what was just resolved above — one factory
    // in place of the two singletons `local_assistant`/`hosted_assistant` used to be. No production
    // caller until this packet; `AppState.assistants` below is the first one.
    let assistants: Arc<dyn assistants::Assistants> = Arc::new(
        assistants::ConfiguredAssistants::new(
            local_model,
            hosted_model,
            hosted_key,
            "http://127.0.0.1:8791".to_string(),
            token_value.clone(),
            pool.clone(),
            // The RESOLVED address, not `execution::runner::OLLAMA_BASE_URL` directly. Identical for an
            // install that named no engine — `local_engine()` resolves absence to Ollama on that
            // same constant — and the whole point for one that named another server.
            local_base_url,
        )
        .with_gemini_key(gemini_key)
        .with_local_engine(local_engine, local_context_tokens)
        .with_agent_clis(
            engines::claude_runner(&models_config),
            models_config.codex_model.clone(),
        ),
    );

    accounts::startup::start(
        pool.clone(),
        Some(quota::client::QuotaClient::new(
            sidecar::QUOTA_ADDR,
            quota_sidecar_token.clone(),
        )),
        data_dir.clone(),
    );
    let state = AppState {
        startup_config: (),
        token: Token(token_value),
        pool,
        runner: primary_runner,
        triage_runner,
        local_triage_disabled,
        utility_model: models_config.utility_model(),
        assistants,
        files_root,
        files_trash,
        // `None` when this machine has no home directory to hang a library off. Resolved here and
        // not per request, like `files_root` above: it is a fact about the machine.
        workflow_library: seeded_library(),
        secrets: std::sync::Arc::new(secrets::OsCredentialStore),
        // The root every file above was read from, so a project's state directory hangs off the
        // same home the daemon reads. `None` was already warned about where it was resolved.
        machine_config_root: machine_config_root.clone(),
        email: Arc::new(state::EmailRuntime::from_config(
            &email_config,
            triage_sandbox,
            email_sidecar_token,
        )),
        voice: Arc::new(integrations::voice::VoiceRuntime::from_config(
            &voice_config,
            voice_cleanup_model,
        )),
        calendar: Arc::new(integrations::calendar::CalendarRuntime::from_config(
            &calendar_config,
        )),
        council: Arc::new(council::CouncilRuntime::new(council_config, council_token)),
        channels: Arc::new(channels::ChannelsRuntime::load(
            machine_config_root.as_deref(),
        )),
        github: Arc::new(integrations::github::GithubRuntime::from_config(
            &github_config,
            github_configured,
            github_binary,
        )),
        browser: Arc::new(browser::BrowserRuntime {
            enabled: browser_config.enabled,
            client: browser_client::BrowserClient::new(
                sidecar::BROWSER_ADDR,
                browser_sidecar_token.clone(),
            ),
            modes: Default::default(),
            seats: Default::default(),
            embedded: Default::default(),
            embedded_forced: Default::default(),
        }),
        web: Arc::new(integrations::web::WebRuntime {
            enabled: web_config.enabled,
            trusted_hosts: web_config.trusted_hosts.clone(),
            retain_pages_days: web_config.retain_pages_days,
            client: web_client::WebClient::new(sidecar::WEB_ADDR, web_sidecar_token.clone()),
            // The local model that reads quarantined pages. It is the same one the voice pillar
            // probed at startup — one local model, one place it is pinned — but the consequence of
            // its absence is the opposite: voice degrades to a raw transcript, and this one
            // REFUSES. A typing aid may fail soft; a barrier may not.
            quarantine_model: models_config.voice_cleanup_model.clone(),
            ollama_base_url: execution::runner::OLLAMA_BASE_URL.to_string(),
            // Shared by web/distill/themes/map; bounded so a hung call frees its gate slot.
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(180))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }),
        quota: Arc::new(quota::QuotaRuntime::new(
            quota::client::QuotaClient::new(sidecar::QUOTA_ADDR, quota_sidecar_token.clone()),
            models_config.active_runner().to_string(),
        )),
        judge: Arc::new(judge::JudgeRuntime::jev()),
        run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        run_tails: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        fleet: Default::default(),
        turns: Default::default(),
        progress_timeout: state::DEFAULT_PROGRESS_TIMEOUT,
        run_timeout: state::DEFAULT_RUN_TIMEOUT,
    };
    // Voice and the browser panel start turns through this hook; `nucleos-core` cannot name the
    // assistant. The slot is shared by every clone of the state, so installing it here covers them all.
    assistant::install_turns(&state);

    let app = http::build_router(state.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", daemon_client::port())).await {
        Ok(listener) => listener,
        // Another daemon won the race since the probe at the top. Not a crash (101): the supervisor
        // must not relaunch into it.
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            let sentence = format!(
                "nucleos-core: port {} is taken ({e}); leaving",
                daemon_client::port()
            );
            tracing::error!("{sentence}");
            eprintln!("{sentence}");
            drop(_log_guard);
            std::process::exit(supervise::EXIT_PORT_BUSY);
        }
        Err(e) => panic!("failed to bind 127.0.0.1:{}: {e}", daemon_client::port()),
    };
    tracing::info!(
        "nucleos-core listening on {}",
        listener.local_addr().unwrap()
    );
    // The development-instance switch gates this process's sidecars and remains separate from the
    // configured machine role. Secrets live in
    // Windows Credential Manager, which is NOT under the data directory — so a secondary instance
    // with its own empty database still loads the real Telegram bot token and the real mail
    // password. Two supervised telegram sidecars poll one account and answer every message twice;
    // two browser or web sidecars fight over the same fixed ports. A second daemon is for
    // exercising this process's own HTTP and MCP surface, and it does that without any of them.
    let sidecars_wanted = is_primary;
    // Only channel adapters consume shared inboxes. Other sidecars keep their established startup
    // behaviour on a secondary machine role.
    let channel_sidecars_wanted = starts_channel_sidecar(sidecars_wanted, &machine_config);
    let scheduled_routines_wanted = runs_scheduled_routine(&machine_config);
    let sidecar_path = sidecar::binary(sidecar::ECHO);
    if sidecars_wanted {
        tokio::spawn(sidecar::supervise(
            sidecar::ECHO.to_string(),
            sidecar_path,
            vec![],
        ));
    }

    // The quota sidecar. Supervised beside `echo` and NOT behind a pillar switch, which is the one
    // choice here worth defending, because every other process that reaches off this machine is
    // opt-in.
    //
    // It reaches a vendor only when the owner already has that vendor's CLI signed in on this
    // machine, and it reads the credential that CLI wrote. On a machine with no Claude Code it
    // makes no outbound call at all — it answers `unmeasured` and stops. So the switch an opt-in
    // would offer is one the owner has already thrown, in the other application, and a second one
    // here would mean the notch ships dark with no settings page to light it.
    if sidecars_wanted {
        tokio::spawn(sidecar::supervise(
            sidecar::QUOTA.to_string(),
            sidecar::binary(sidecar::QUOTA),
            sidecar::quota_env(&daemon_client::daemon_url(), &quota_sidecar_token),
        ));
        tracing::info!(addr = sidecar::QUOTA_ADDR, "quota sidecar supervised");
    }

    // The browser sidecar. Started only when the pillar is on, like the web one beside it.
    //
    // Before it starts, every session this database still calls open is retired. Spec §9.1: the
    // adapter is the parent of the browsers, so a daemon restart takes every live session with it —
    // and a row saying "open" about a browser that no longer exists is worse than no row at all,
    // because the shell would offer to take the wheel of it.
    if browser_config.enabled {
        match browser::retire_open_sessions(&state.pool, &chrono::Utc::now().to_rfc3339()).await {
            Ok(retired) if retired > 0 => {
                tracing::warn!("retired {retired} browsing session(s) left open by a previous run")
            }
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "could not retire open browsing sessions"),
        }

        let path = sidecar::binary(sidecar::BROWSER);
        let env = sidecar::browser_env(
            &daemon_client::daemon_url(),
            &browser_sidecar_token,
            &browser_config,
        );
        if sidecars_wanted {
            tokio::spawn(sidecar::supervise(sidecar::BROWSER.to_string(), path, env));
        }
        tracing::info!(
            max_sessions = browser_config.max_sessions,
            "browser sidecar supervised"
        );
    }

    // The remote gateway. Armed <=> `remote.yaml` enables it AND validates; every other outcome
    // deletes the gateway's key, so a half-configured or switched-off install authenticates nothing.
    // Only the key minted for `Service::Remote` reaches the child — never the control token.
    if sidecars_wanted {
        remote::setup::allow_gateway();
    }
    let remote_valid = match remote_config.validate() {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "remote.yaml is invalid; remote access stays off");
            false
        }
    };
    if remote_config.enabled && remote_valid {
        match auth::mint_service_token(&state.pool, auth::Service::Remote).await {
            Ok(remote_key) => {
                let dist_dir = std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
                    .map(|dir| remote::setup::resolve_dist_dir(&remote_config, &dir))
                    .unwrap_or_else(|| "dist-remote".into())
                    .to_string_lossy()
                    .into_owned();
                let env = sidecar::remote_env(
                    &daemon_client::daemon_url(),
                    &remote_key,
                    &remote_config,
                    &dist_dir,
                );
                // Tracked, so the setup wizard can replace or stop it later.
                remote::setup::launch_gateway(env);
                tracing::info!(origin = %remote_config.public_origin, "remote gateway supervised");
            }
            Err(error) => {
                tracing::error!(%error, "could not mint the remote gateway's key; it will not start");
            }
        }
    } else if let Err(error) = remote::disarm(&state.pool).await {
        tracing::error!(%error, "could not delete the remote gateway's key");
    }

    // The web sidecar. Started only when the pillar is on: an unstarted one means `/web/*` answers
    // 502, which is the honest reading of "there is nothing to ask".
    if web_config.enabled {
        // The key is optional and its absence is not fatal — `/fetch` works without a search
        // provider, so an installation with no API key can still be handed a URL to read.
        let search_key = match secrets::load_secret(WEB_SEARCH_KEY) {
            Ok(Some(key)) => key,
            Ok(None) => {
                tracing::info!("no web search key stored; the sidecar will serve reads only");
                String::new()
            }
            Err(error) => {
                tracing::warn!(%error, "could not read the web search key; serving reads only");
                String::new()
            }
        };
        let path = sidecar::binary(sidecar::WEB);
        let env = sidecar::web_env(
            &daemon_client::daemon_url(),
            &web_sidecar_token,
            &web_config,
            &search_key,
        );
        if sidecars_wanted {
            tokio::spawn(sidecar::supervise(sidecar::WEB.to_string(), path, env));
        }
        tracing::info!(provider = %web_config.provider, "web sidecar supervised");

        // Retention. Hourly rather than on a timer tied to reads: a cache that is never read again
        // must still empty, or "30 days" means "30 days after the last time anyone looked".
        background::spawn_web_retention_loop(state.clone());
    }
    // The v1 Telegram supervisor is gone on purpose: the channel registry launches the v2 adapter
    // (`channels::registry::launch_all`, below). Two supervisors on one bot would both long-poll
    // `getUpdates` and Telegram answers the loser with a 409.
    // Starts again the tree nodes that boot recovery left without a run. Once per boot, off the
    // startup path: each start creates a run.
    // Then takes up again the spec finishes the restart cut off, after tree recovery so that each
    // adopts the trees its specs already have: the restart writes an intent per project and one
    // sweep runs them. Off the startup path, since a finish waits on its trees.
    tokio::spawn({
        let state = state.clone();
        async move {
            if let Some(resumed) = resumed_trees {
                let relaunched = tree_job::open::relaunch_resumed(&state, &resumed).await;
                tracing::info!(
                    started = relaunched.started.len(),
                    skipped = relaunched.skipped.len(),
                    "relaunched tree nodes"
                );
            }
            spec_backlog::finish::resume_finishes(&state).await;
            spec_backlog::finish::sweep_finishes(&state).await;
        }
    });
    // Retries the finish intents a pass left (disk short) or a busy claim skipped.
    tokio::spawn(spec_backlog::finish::run_sweep_loop(state.clone()));
    if scheduled_routines_wanted {
        tokio::spawn(execution::scheduler::run_scheduler(state.clone()));
    }
    background::spawn_conductor_liveness_loop(state.clone());
    // Closes a tree node the moment its run ends; the sweep above stays as the backstop.
    tree_job::run_end::spawn_listener(state.clone());
    if scheduled_routines_wanted {
        // Its own loop, not a step inside the scheduler's: a job pass can sit inside `run_gate` for the
        // whole gate timeout, and sharing a loop would stall every scheduled rule in the daemon behind
        // one project's test suite.
        tokio::spawn(execution::job::run_job_loop(state.clone()));
    }
    // Holds the machine awake while a run is live (setting `keep_awake_while_working`, on by default).
    tokio::spawn(shutdown::run_keep_awake_loop(
        state.pool.clone(),
        keep_awake_config.keep_awake_while_working,
    ));
    // AFTER `execution::runs::reconcile_orphaned_runs`, which ran near the top of this function and is what
    // marks the abandoned subprocesses `interrupted` — the ordering this depends on, and the same
    // one `execution::job::reconcile_orphaned_jobs` respects. Awaited rather than spawned, so the loop below
    // never meets a half-reconciled run.
    if let Err(error) = team::reconcile_orphaned_team_runs(&state).await {
        tracing::warn!(%error, "could not reconcile the team runs a previous daemon left behind");
    }
    // Its own loop again, and for this pillar's own reason rather than the job's: a team pass
    // launches up to `max_parallel` subprocesses and writes files at a cadence nothing else in the
    // house shares. It runs no gate, so the argument above does not transfer — this one stands on
    // its own.
    tokio::spawn(team::run_team_loop(state.clone()));
    tokio::spawn(team::run_workspace_gc_loop(state.clone()));
    if scheduled_routines_wanted {
        // A third loop and not a branch in either of the two above. What DECIDES that a department
        // starts is a different question from how it runs — the same separation `scheduler.rs` has from
        // `job.rs` — and it could not have gone in `scheduler_tick` at all: that loop is per project,
        // and a department has no project, no root and no HEAD.
        tokio::spawn(team::trigger::run_team_trigger_loop(state.clone()));
        tokio::spawn(repo_trigger::run_repo_poller(state.clone()));
    }
    tokio::spawn(execution::worktree::run_gc(state.pool.clone()));
    // Plan 2026-10-17 F1: every session in a rostered project gets the `verify` box, the main
    // checkout's and a worktree added by hand included, unless the owner switched it off.
    tokio::spawn(verify::provision::run_reconcile_loop(state.pool.clone()));
    // The worktree GC's counterpart inside the database. It collects the directories a finished run
    // leaves on disk; this expires the transcript it leaves in `runs`, the events it leaves in
    // `run_events`, and eventually its line in the feed. Nothing removed any of those, so all three
    // grew for as long as the daemon was ever used — and a transcript is stored twice and indexed a
    // third time, so they grew at three times the obvious rate.
    // The same loop takes the weekly database copy, on the primary instance only, and runs the
    // consolidator, which lives in `nucleos-app` and so is handed in here.
    tokio::spawn(execution::runs::run_retention_loop(
        state.clone(),
        is_primary,
        Some(std::sync::Arc::new(consolidate::Consolidator)),
    ));
    // Slot occupancy every minute, rolled into daily rows, for the analytics page's pressure
    // metric (spec analytics-pipeline §5.3). Its own loop: the retention loop is hourly and this
    // is per minute, and neither belongs on the slot acquire/release path.
    tokio::spawn(analytics_pipeline::sampler::run_slot_sampler(
        state.pool.clone(),
    ));
    // The distiller: turns closed jobs queued by the job loop and the vcs queue into learnings.
    tokio::spawn(models::local_gate::background(distill::run_distill_loop(
        state.clone(),
    )));
    // The owner's notes: the embedding backfill (best-effort, woken by every create/edit) and the
    // once-a-week review message. Neither blocks a note write or reaches a prompt.
    tokio::spawn(models::local_gate::background(
        owner_notes::embeddings::run_loop(state.clone()),
    ));
    tokio::spawn(owner_notes::review::run_weekly_loop(state.clone()));
    // A node's sender: pushes the outbox to its central; does nothing unless the role is `node`.
    tokio::spawn(central::sender::run_loop(state.clone()));
    // Its own loop: the cadence is file I/O over the transcripts directory, independent of runs.
    let devtime_projects_dir = if devtime_config.projects_dir.trim().is_empty() {
        commands::home().map(|home| home.join(".claude").join("projects"))
    } else {
        Some(std::path::PathBuf::from(&devtime_config.projects_dir))
    };
    // A `--settings-reset` or `--settings-rollback` run while the daemon was stopped changed the thresholds
    // without the HTTP hook: void the pending rows decided under the old ones before anything new is
    // decided (skipped while the `devtime` document is unreadable: its defaults are not the owner's).
    devtime::void_stale_at_startup(&state.pool, &devtime_config.actions, devtime_readable).await;
    tokio::spawn(devtime::run_ingest_loop(
        devtime_pool,
        devtime_config,
        devtime_projects_dir,
    ));
    // The devtime cost's prices, kept fresh by the daemon rather than by somebody remembering
    // `scripts/refresh-models.py`. Installed for the "refresh prices" button even when the `models`
    // document turns `auto_refresh_prices` off: the loop reads that per tick, the button ignores it.
    let refresher = Arc::new(price_refresh::Refresher::for_daemon(state.pool.clone()));
    price_refresh::install(Arc::clone(&refresher));
    tokio::spawn(price_refresh::run_refresh_loop(refresher));
    // `POST /verify` submits to it, so the handlers need the very instance the worker drains: it is
    // parked in `verify::install` (an `OnceLock`, because `AppState` is built literally in dozens of
    // places) before the worker starts. The restart above hands interrupted units straight back to it.
    let admission = Arc::new(execution::admission::AdmissionBook::from_config(
        &verify_config.admission,
    ));
    let admission_enabled = verify_config.admission.enabled;
    let verify_executor = verify::exec::Executor::with_warm_home(
        state.pool.clone(),
        verify_config,
        machine_config_root.clone(),
        machine_config_root.as_deref().map(nucleos_core::warm::home),
    );
    verify::install(verify_executor.clone());
    // A graph node that names an `agent:` launches as that catalogue agent (agent spec section 13).
    execution::job::install_launcher(Arc::new(execution::job::CatalogAgentLauncher));
    if admission_enabled {
        // The runs' heavy commands and verify units draw on one budget, verify first.
        execution::admission::install(admission.clone());
        verify_executor.share_budget(admission.clone());
        // Reclaim the grants and waiters of runs that no longer exist.
        let sweep_state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                ticker.tick().await;
                let live: std::collections::HashSet<i64> = sweep_state
                    .run_handles
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .keys()
                    .copied()
                    .collect();
                admission.sweep(&live);
            }
        });
    }
    // Off for every project unless its rules set `gate_after_land`.
    tokio::spawn(verify::postgate_worker::run_postgate_worker(
        verify_executor.clone(),
    ));
    // Opens the correction run of a `fix/` branch the gate worker prepared; with `revert_on_red` off
    // for every project there is never one, and a pass reads an empty query.
    if scheduled_routines_wanted {
        tokio::spawn(verify::postgate_worker::run_correction_loop(state.clone()));
    }
    tokio::spawn(verify::exec::run_executor(verify_executor));
    startup::rearm_verify_wakes(&state).await;
    tokio::spawn(execution::vcs::run_queue_worker(
        state.pool.clone(),
        std::sync::Arc::new(execution::git_exec::GitExecutor {
            pool: Some(state.pool.clone()),
            verify: verify::installed(),
            ..execution::git_exec::GitExecutor::default()
        }),
    ));
    // Its own loop and not a step inside the queue worker's, for the reason `resolver.rs` opens
    // with: the worker holds a pool and a repository lock, and starting an agent needs an
    // `AppState` and the time an agent takes. The queue escalates and lets go; this picks the
    // conflict up afterwards.
    if scheduled_routines_wanted {
        tokio::spawn(resolver::run_resolution_loop(state.clone()));
        // A ticket nobody took gets a run after ten minutes, at most twice per key, then a decision.
        tokio::spawn(task_claims::launch::run_launch_loop(state.clone()));
        // The CI of the shas the automations pushed. Its own loop and not a step of the resolver's:
        // that one holds repository locks, and this one only talks to `gh` and the database.
        tokio::spawn(automations::ci_watch::run_ci_watch_loop(state.clone()));
    }
    // Only when a local model is already configured, and reusing the triage one rather than adding
    // a key: this reads mail-derived text, which is the text that model was chosen for, and
    // `web.rs` sets the precedent of one local model pinned in one place serving more than one
    // reader. Without it the sweep simply never runs, and the observation table stays empty —
    // which is the correct behaviour for a measurement nobody asked for.
    if let Some(model) = models_config.local_triage_model.clone() {
        tokio::spawn(models::local_gate::background(
            governance::pii_shadow::run_sweep_loop(
                state.pool.clone(),
                execution::runner::OLLAMA_BASE_URL.to_string(),
                model,
            ),
        ));
    }

    // Spawned whether or not the pillar is enabled: the loop also owns retention, and bodies
    // already stored do not stop needing to expire because polling was switched off.
    tokio::spawn(governance::triage::run_triage_loop(state.clone()));

    // Unconditional for exactly the reason above, applied to dictations. Gating this on the pillar
    // being armed would FREEZE the transcript history at the moment somebody switched voice off, which
    // is the opposite of what switching it off is for — the recordings of what they said would then
    // outlive the feature that made them.
    tokio::spawn(integrations::voice::run_retention_loop(state.clone()));
    // Held notifications are reconciled at startup for the same reason orphaned runs and stranded
    // approvals are: the daemon may have been down when the meeting ended, and a queue that only
    // drains on the tick would sit there until the NEXT meeting ended instead.
    match integrations::notify::flush_due(&state.pool).await {
        Ok(delivered) if delivered > 0 => {
            tracing::warn!("delivered {delivered} notification(s) held over from a previous run")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not flush held notifications on startup"),
    }
    tokio::spawn(integrations::notify::run_flush_loop(state.clone()));
    // Messages a previous daemon left waiting are sent once, here; afterwards every slot release drains.
    tokio::spawn(assistant::drain_waiting_queues(state.clone()));
    // Carry the v1 Telegram state over first (a failure is logged, the SQL migration already ran),
    // then launch the adapters: that fills the secrets cache `channel_instances_exist` reads.
    // A secondary daemon (a test run) must not import, and above all must not retire, the
    // machine's v1 files.
    if channel_sidecars_wanted {
        channels::telegram_switch::run_or_warn(&state).await;
    }
    channels::registry::launch_all(&state, channel_sidecars_wanted).await;
    // Channel loops start only when a channel instance exists (a channel with its secrets present).
    // Seeding runs first so the turn watermark and the routing cursors exist before the first
    // discover/route_once.
    if channel_sidecars_wanted
        && !channels::registry::all().is_empty()
        && channels::registry::channel_instances_exist(&state)
    {
        let cadence = channels::bus::Cadence::default();
        channels::routing::seed_all(&state).await;
        tokio::spawn(channels::replies::run_replies_loop(
            state.clone(),
            channels::bus::ChannelsBus::from_wake(),
            cadence.clone(),
        ));
        tokio::spawn(channels::routing::run_routing_loop(
            state.clone(),
            channels::bus::ChannelsBus::from_wake(),
            cadence,
        ));
    }
    // Hourly TTL pruning of the channel tables; cheap, always on.
    tokio::spawn(channels::run_housekeeping(state.clone()));

    // The email pillar starts only after its hook barrier has been PROVEN, and the proof can only
    // be attempted once this listener is serving — the hook reaches the daemon over HTTP, and a
    // daemon that is not up yet produces `ask_daemon.py`'s fail-closed `block`, which looks like
    // success and proves nothing (spec §5.5). Hence a task that waits for `axum::serve` below
    // rather than a check inline here.
    if state.email.enabled {
        let state = state.clone();
        tokio::spawn(async move {
            match governance::triage::verify_hook_barrier(
                &state.pool,
                &state.email.sandbox,
                &daemon_client::daemon_url(),
                &state.token.0,
            )
            .await
            {
                Ok(()) => {
                    state
                        .email
                        .armed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    tracing::info!("email triage barrier verified — the pillar is armed");
                }
                // Off rather than unprotected. The pillar's whole premise is that untrusted content
                // never meets a tool, and an unproven barrier is not a barrier.
                Err(error) => {
                    tracing::error!(
                        %error,
                        "email triage barrier could not be verified — the pillar stays OFF"
                    );
                    return;
                }
            }
            // Supervision needs all three: enabled, a password, and a PROVEN barrier. Any one
            // missing leaves the sidecar unstarted and the mailbox untouched — the pillar is off
            // rather than half-on.
            match secrets::load_secret(EMAIL_PASSWORD_KEY) {
                Ok(Some(password)) => {
                    // Its own key, minted above before `AppState` was built and read back from it
                    // here so the sidecar and the send route present the same one. An absent key
                    // leaves the sidecar unstarted rather than started with the control token: this
                    // process parses MIME written by strangers, and the fallback that hands it
                    // everything is the arrangement being removed.
                    match state.email.sidecar_token.as_deref() {
                        Some(token) => {
                            let path = sidecar::binary(sidecar::EMAIL);
                            let env = sidecar::email_env(
                                &daemon_client::daemon_url(),
                                token,
                                &email_config,
                                &password,
                            );
                            if channel_sidecars_wanted {
                                tokio::spawn(sidecar::supervise(
                                    sidecar::EMAIL.to_string(),
                                    path,
                                    env,
                                ));
                            }
                            tracing::info!("email sidecar supervised");
                        }
                        None => tracing::error!(
                            "could not mint the email sidecar's token — the sidecar will not start"
                        ),
                    }
                }
                Ok(None) => tracing::warn!(
                    "no email-imap-password stored — the email sidecar will not start (set with --set-email-password)"
                ),
                Err(error) => {
                    tracing::warn!(%error, "could not read the email password from the system credential store")
                }
            }
        });
    } else if email_config_found {
        tracing::info!("email pillar disabled (the email settings say enabled: false)");
    } else {
        // Not the same thing, and saying so cost a diagnosis: "off because there is no document"
        // and "off because it says so" are two different sentences, and a daemon that reports the
        // wrong one sends somebody to edit the wrong place.
        tracing::info!("email pillar off — no email settings document");
    }

    // A held long-poll (`/hooks/ask-wait`) would keep graceful shutdown waiting forever, and the
    // old binary alive under the installer; after the deadline the process just leaves. The
    // watchdog runs on its own OS thread, so it outlives the runtime.
    // A restart leaves with the exit the supervisor relaunches on (`relaunch::exit_code_for_stop`);
    // any other stop is a plain 0. The relauncher, when there is one, was spawned before the stop.
    http::spawn_exit_watchdog(std::time::Duration::from_secs(10), || {
        std::process::exit(relaunch::exit_code_for_stop())
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(http::shutdown_requested())
        .await
        .unwrap();
    // Returned, not `exit`ed, so a restart (21) unwinds like a plain stop (0): locals drop, the
    // runtime drops and its `kill_on_drop` sidecars are killed, the log guard flushes.
    std::process::ExitCode::from(u8::try_from(relaunch::exit_code_for_stop()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secondary_daemon_starts_no_channel_sidecar() {
        let machine = config::MachineConfig {
            name: None,
            role: config::MachineRole::Secondary,
        };

        assert!(!starts_channel_sidecar(true, &machine));
    }

    #[test]
    fn a_secondary_daemon_runs_no_scheduled_routine() {
        let machine = config::MachineConfig {
            name: None,
            role: config::MachineRole::Secondary,
        };

        assert!(!runs_scheduled_routine(&machine));
    }

    #[test]
    fn a_primary_role_on_a_secondary_instance_starts_no_channel_sidecar_but_runs_scheduled_routines()
     {
        let machine = config::MachineConfig {
            name: None,
            role: config::MachineRole::Primary,
        };

        assert!(!starts_channel_sidecar(false, &machine));
        assert!(runs_scheduled_routine(&machine));
    }

    /// A team that never ran is not drawn as an empty table.
    ///
    /// This is today's case -- `team_runs` is at zero -- and a table of zeros read as
    /// approval. Nothing was approved: nothing happened.
    #[test]
    fn a_team_that_never_ran_is_drawn_as_that_and_not_as_an_empty_table() {
        let drawn = render_pressure(&serde_json::json!({
            "outcome": "never_ran",
            "team": "NucleOS",
        }));

        assert_eq!(drawn, "team NucleOS · never ran");
    }

    /// What was not measured is written `—`, never `0`.
    ///
    /// A missing peak and a fit that refused to exist are the two things a careless drawing turns
    /// into zeros -- and a zero here is a claim about a window nobody measured.
    #[test]
    fn what_was_not_measured_is_drawn_as_a_dash_and_never_as_a_zero() {
        let drawn = render_pressure(&serde_json::json!({
            "outcome": "measured",
            "team": "NucleOS",
            "job": "job-1",
            "rounds": 1,
            "items_measured": 1,
            "items_without_run": 0,
            "items_without_steps": 0,
            "rollups": [{
                "round": 1,
                "agent_name": "Nucleo",
                "items": 1,
                "compacted_items": 0,
                "peak_p50": serde_json::Value::Null,
                "peak_p90": serde_json::Value::Null,
                "steps_median": 3,
                "fit": {"kind": "insufficient"},
                "verdicts": [],
            }],
        }));

        assert!(drawn.contains("job job-1"), "the job appears: {drawn}");
        let row = drawn.lines().last().expect("the rollup row");
        assert!(row.contains("Nucleo"), "the agent appears: {row}");
        // The two peaks, the three columns of the fit that does not exist, and the verdict that is
        // absent. The counts that are zero -- `comp`, `sem run` -- stay zero on purpose: those
        // were measured.
        assert_eq!(
            row.matches('—').count(),
            6,
            "every unmeasured cell is drawn as a dash: {row}"
        );
    }

    /// A fit that exists is drawn with its R2 beside it.
    ///
    /// The R2 is not decoration: with one variable and heterogeneous tasks this is population
    /// diagnostics, and an intercept without it is read with a confidence it does not have.
    #[test]
    fn a_fit_that_exists_is_drawn_with_its_r2_beside_it() {
        let drawn = render_pressure(&serde_json::json!({
            "outcome": "measured",
            "team": "NucleOS",
            "job": "job-1",
            "rounds": 1,
            "items_measured": 3,
            "items_without_run": 0,
            "items_without_steps": 0,
            "rollups": [{
                "round": 1,
                "agent_name": "Nucleo",
                "items": 3,
                "compacted_items": 1,
                "peak_p50": 120_000,
                "peak_p90": 180_000,
                "steps_median": 4,
                "fit": {"kind": "line", "intercept": 50_000.0, "slope": 1_400.0, "r2": 0.87},
                "verdicts": ["split_speciality", "trim_prompt"],
            }],
        }));

        assert!(drawn.contains("50000"), "the intercept: {drawn}");
        assert!(drawn.contains("0.87"), "the R2: {drawn}");
        assert!(
            drawn.contains("split_speciality, trim_prompt"),
            "both verdicts, not just the first: {drawn}"
        );
    }

    /// `nucleos-core --land` on its own is what almost every session types, and it has to keep
    /// meaning what it has always meant. An argument that is not there is not an error.
    #[test]
    fn a_land_with_nothing_after_it_names_no_target() {
        let args = ["nucleos-core".to_owned(), "--land".to_owned()];
        assert_eq!(land_target_from(&args), None);
    }

    /// The branch is the argument straight after the flag, and what follows it is not this
    /// function's business.
    #[test]
    fn a_land_takes_the_branch_that_follows_it() {
        let args = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            "release".to_owned(),
            "--verbose".to_owned(),
        ];
        assert_eq!(land_target_from(&args), Some("release".to_owned()));
    }

    /// The same when the branch ends the command line, which is how it is actually typed. The
    /// `get(at + 1)` is what keeps this from being an index past the end.
    #[test]
    fn a_land_takes_a_branch_that_ends_the_command_line() {
        let args = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            "release".to_owned(),
        ];
        assert_eq!(land_target_from(&args), Some("release".to_owned()));
    }

    /// A session that wrote `--land --something` meant the flag. Reading the next flag as a
    /// branch name would send a typo to the daemon as a landing target, and the daemon would
    /// refuse it with a message about a branch nobody ever asked for.
    #[test]
    fn a_land_followed_by_another_flag_names_no_target() {
        let args = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            "--verbose".to_owned(),
        ];
        assert_eq!(land_target_from(&args), None);
    }

    /// And a command line with no `--land` at all has no target to find, however many other
    /// arguments it carries.
    #[test]
    fn a_command_line_without_land_names_no_target() {
        let args = [
            "nucleos-core".to_owned(),
            "--pressure".to_owned(),
            "--team".to_owned(),
            "NucleOS".to_owned(),
        ];
        assert_eq!(land_target_from(&args), None);
    }

    /// `--land=release` is the form that used to fall past the guard and start a daemon. It reads
    /// as the same request the space-separated form does, because that is the only thing a person
    /// who typed it can have meant.
    #[test]
    fn a_land_joined_by_an_equals_names_the_branch_after_it() {
        let args = ["nucleos-core".to_owned(), "--land=release".to_owned()];
        assert_eq!(land_target_from(&args), Some("release".to_owned()));
    }

    /// The two empty forms, and the asymmetry between them is the deliberate answer rather than an
    /// oversight: `--land=` carries no value to send, while `--land ""` carries one and goes as it
    /// was typed — the daemon reads an empty target as the integration branch, which is where a
    /// bare `--land` was going anyway.
    #[test]
    fn an_empty_equals_names_no_target_and_an_empty_argument_travels_as_typed() {
        let joined = ["nucleos-core".to_owned(), "--land=".to_owned()];
        assert_eq!(land_target_from(&joined), None);

        let separate = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            String::new(),
        ];
        assert_eq!(land_target_from(&separate), Some(String::new()));
    }

    /// One `--land` is what anybody types, so the answer to two of them is worth pinning rather
    /// than leaving to whichever way the scan happens to run: the FIRST spelling is the command,
    /// and a second one is a mistake rather than an override. It holds across the two forms, which
    /// is the half a separate scan for `--land=` would have got wrong.
    #[test]
    fn the_first_land_wins_whichever_form_the_others_take() {
        let separated = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            "trunk".to_owned(),
            "--land".to_owned(),
            "release".to_owned(),
        ];
        assert_eq!(land_target_from(&separated), Some("trunk".to_owned()));

        let separated_then_joined = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            "trunk".to_owned(),
            "--land=release".to_owned(),
        ];
        assert_eq!(
            land_target_from(&separated_then_joined),
            Some("trunk".to_owned())
        );

        let joined_then_separated = [
            "nucleos-core".to_owned(),
            "--land=release".to_owned(),
            "--land".to_owned(),
            "trunk".to_owned(),
        ];
        assert_eq!(
            land_target_from(&joined_then_separated),
            Some("release".to_owned())
        );
    }

    /// A shell that kept the space in `--land " --verbose"` hands this one argument that is a flag
    /// wearing a space. The daemon trims before it decides what a target is, so this has to trim
    /// before it decides what a flag is — otherwise the CLI calls it a branch and the daemon calls
    /// it a flag, and the two ends of one argument disagree.
    #[test]
    fn an_argument_a_shell_padded_with_a_space_is_still_a_flag() {
        let args = [
            "nucleos-core".to_owned(),
            "--land".to_owned(),
            " --verbose".to_owned(),
        ];
        assert_eq!(land_target_from(&args), None);
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    /// Every part of a packaging request is required: a version is written once, so a guessed
    /// folder or manifest would be a permanent mistake.
    #[test]
    fn packaging_needs_every_argument_and_takes_them_in_any_flag_order() {
        let parsed = workflow_package_args(&words(
            "nucleos-core --workflow-package dev 1.0.0 --manifest m.yaml --from /p",
        ))
        .unwrap();
        assert_eq!(parsed.0, "dev");
        assert_eq!(parsed.1, "1.0.0");
        assert_eq!(
            parsed.2,
            PackageFrom::Project {
                root: std::path::PathBuf::from("/p"),
                manifest: std::path::PathBuf::from("m.yaml"),
            }
        );

        let parsed = workflow_package_args(&words(
            "nucleos-core --workflow-package nucleos-dev 2.0.0 --source core/assets/nucleos-dev",
        ))
        .unwrap();
        assert_eq!(parsed.0, "nucleos-dev");
        assert_eq!(
            parsed.2,
            PackageFrom::Source(std::path::PathBuf::from("core/assets/nucleos-dev"))
        );

        for line in [
            "nucleos-core --workflow-package dev --from /p --manifest m.yaml",
            "nucleos-core --workflow-package dev 1.0.0 --from /p",
            "nucleos-core --workflow-package dev 1.0.0 --from --manifest m.yaml",
            "nucleos-core --workflow-package dev 1.0.0 --source",
            // Two sources at once is a mistake, not a choice to be made for the caller.
            "nucleos-core --workflow-package dev 1.0.0 --source /s --manifest m.yaml",
            "nucleos-core --workflow-package dev 1.0.0 --source /s --from /p --manifest m.yaml",
        ] {
            assert!(workflow_package_args(&words(line)).is_err(), "{line}");
        }
    }

    /// A named checkout is sent as given, made absolute; no name means the working directory.
    #[test]
    fn agents_sync_flag_is_recognised() {
        assert!(agents_sync_flag(&words("nucleos-core --agents-sync")));
        assert!(!agents_sync_flag(&words("nucleos-core --workflow-sync")));
        assert!(!agents_sync_flag(&words("nucleos-core")));
    }

    #[test]
    fn workflow_sync_names_the_argument_or_the_working_directory() {
        let named = workflow_sync_target(&words("nucleos-core --workflow-sync some/tree")).unwrap();
        assert!(std::path::Path::new(&named).is_absolute());
        assert!(named.replace('\\', "/").ends_with("some/tree"));

        let bare = workflow_sync_target(&words("nucleos-core --workflow-sync")).unwrap();
        assert_eq!(
            std::path::PathBuf::from(bare),
            std::path::absolute(std::env::current_dir().unwrap()).unwrap()
        );
    }

    /// `--project` names which of several projects on one repository the sync is for; absent, the
    /// daemon decides alone, and a flag with no value is refused rather than read as absent.
    #[test]
    fn workflow_sync_passes_the_named_project_through() {
        let line = "nucleos-core --workflow-sync some/tree --project beta";
        assert_eq!(
            workflow_sync_project(&words(line)).unwrap().as_deref(),
            Some("beta")
        );
        assert!(
            workflow_sync_target(&words(line))
                .unwrap()
                .replace('\\', "/")
                .ends_with("some/tree")
        );

        // The flag right after `--workflow-sync` is not mistaken for the checkout, and a checkout
        // after it is still found.
        let before = "nucleos-core --workflow-sync --project beta some/tree";
        assert!(
            workflow_sync_target(&words(before))
                .unwrap()
                .replace('\\', "/")
                .ends_with("some/tree")
        );
        let bare = "nucleos-core --workflow-sync --project beta";
        assert_eq!(
            std::path::PathBuf::from(workflow_sync_target(&words(bare)).unwrap()),
            std::path::absolute(std::env::current_dir().unwrap()).unwrap()
        );
        assert_eq!(
            workflow_sync_project(&words(bare)).unwrap().as_deref(),
            Some("beta")
        );

        assert_eq!(
            workflow_sync_project(&words("nucleos-core --workflow-sync some/tree")).unwrap(),
            None
        );
        for line in [
            "nucleos-core --workflow-sync some/tree --project",
            "nucleos-core --workflow-sync --project --other",
        ] {
            assert!(workflow_sync_project(&words(line)).is_err(), "{line}");
        }
    }

    /// The daemon's ambiguity refusal is printed as the choice it is, one candidate per line with
    /// the flag that picks it; any other body is not this refusal.
    #[test]
    fn an_ambiguous_sync_is_printed_as_a_choice() {
        let body = serde_json::json!({
            "refusal": "ambiguous_project",
            "candidates": [
                { "project_id": "alpha", "project_root": "C:/repo" },
                { "project_id": "beta", "project_root": "C:/repo" },
            ],
        });
        let said = ambiguous_sync_message(&body.to_string()).unwrap();
        assert!(said.contains("alpha") && said.contains("beta"), "{said}");
        assert!(said.contains("--project"), "{said}");
        assert_eq!(
            said.lines().filter(|line| line.contains("C:/repo")).count(),
            2
        );

        assert!(ambiguous_sync_message(r#"{"refusal":"no_project"}"#).is_none());
        assert!(ambiguous_sync_message("not json").is_none());
    }

    /// The daemon names its version without starting anything, and that version is the repository's
    /// `VERSION`: the shell compares the two after an update, so a daemon built from a stale crate
    /// version would be reported as a mismatch forever.
    #[test]
    fn the_version_flag_prints_the_crate_version_and_starts_nothing() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();

        assert_eq!(
            version_output(&args(&["nucleos-core", "--version"])),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(version_output(&args(&["nucleos-core"])), None);
        // The program name is not a flag, whatever it is called.
        assert_eq!(version_output(&args(&["--version"])), None);
        assert_eq!(
            env!("CARGO_PKG_VERSION"),
            include_str!("../../VERSION").trim(),
            "core/Cargo.toml disagrees with VERSION: run scripts/bump-version.py"
        );
    }
}
