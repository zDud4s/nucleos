//! §spec email-pillar

use crate::auth::Token;
use crate::execution::runner::CommandRunner;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::AbortHandle;

/// A runtime built on first use whose type lives in a crate above this one (`nucleos-app`), so
/// `AppState` cannot name it: the slot holds it erased and its owner reads it back with
/// [`LateSlot::get_or_init`]. One slot holds one type; `Default` is empty and inert.
#[derive(Default)]
pub struct LateSlot(std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>);

impl LateSlot {
    pub fn get_or_init<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> Arc<T>) -> Arc<T> {
        self.0
            .get_or_init(|| init())
            .clone()
            .downcast::<T>()
            .expect("a LateSlot holds a single type")
    }

    /// The value, or `None` while nothing has been put in the slot. Never builds one.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.0.get().map(|value| {
            value
                .clone()
                .downcast::<T>()
                .expect("a LateSlot holds a single type")
        })
    }

    /// Puts `value` in an empty slot; a slot already filled keeps what it has.
    pub fn set<T: Send + Sync + 'static>(&self, value: Arc<T>) {
        let _ = self.0.set(value);
    }
}

/// `(pool, router, session_id, decision_id)`: report to the router what devtime's attempt marks
/// verified for a run that ended. Returns at once.
pub type DevtimeRunEnd = fn(SqlitePool, Arc<crate::models::route_advice::Router>, String, String);

/// The run-end path's way into devtime, which lives in `nucleos-app`. The daemon registers it at
/// startup; empty (as in every library test) means nothing is reported.
pub static DEVTIME_RUN_END: std::sync::OnceLock<DevtimeRunEnd> = std::sync::OnceLock::new();

/// Production default for how long a single run may take before it's marked `"timed_out"` and its
/// process killed. Tests override `AppState.run_timeout` to something much shorter.
///
/// This is the clock for a run somebody is waiting on. Autonomous runs get a longer one — see
/// [`AUTONOMOUS_RUN_TIMEOUT_MULTIPLIER`].
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(600);

/// How much longer an autonomous run may take than an interactive one.
///
/// A wall clock and a progress deadline answer different questions. The progress deadline
/// ([`DEFAULT_PROGRESS_TIMEOUT`]) is the one that catches a run that has stopped getting anywhere;
/// the wall clock is a backstop against a run that keeps making progress and never finishes. Set
/// below the length of an ordinary task, a backstop stops being a backstop and becomes the usual
/// way runs end.
///
/// Measured: three `worktree` runs of one real task were killed at the 600-second base wall clock
/// with 400+ streamed events each and nothing stuck; a worktree run does setup, edits, a build and
/// a gate, and 10 minutes does not buy that. An overnight autonomous run was then killed at exactly
/// 30 minutes (this deadline, not the progress one) mid-task, minutes after committing finished work.
///
/// So 12, which is two hours, and a bound rather than a removal: an autonomous run must not be able
/// to run all day.
///
/// What catches a run that has genuinely hung is [`DEFAULT_PROGRESS_TIMEOUT`]: five minutes of
/// silence kills a wedged run whatever this says, so this one can be generous. A higher ceiling
/// exposes only a run that keeps streaming and never finishes, which is bounded by money (about
/// $3 an hour).
pub const AUTONOMOUS_RUN_TIMEOUT_MULTIPLIER: u32 = 12;

/// Production default for how long a run may stay silent between streamed events.
///
/// This measures silence, not total run duration. The independent `DEFAULT_RUN_TIMEOUT` remains
/// unchanged at 600 seconds.
pub const DEFAULT_PROGRESS_TIMEOUT: Duration = Duration::from_secs(300);

/// How much longer an autonomous run may stay silent than an interactive one.
///
/// The sibling of [`AUTONOMOUS_RUN_TIMEOUT_MULTIPLIER`], and it exists for the mirror image of that
/// constant's reason. The wall clock catches a run that never finishes; this deadline catches one
/// that has stopped getting anywhere. Set below the length of a single legitimate step, it stops
/// catching stuck runs and starts catching busy ones.
///
/// Measured: `cargo check --tests` on this workspace takes 2m42s warm, and the full gate
/// (`scripts/gates.sh core`) is longer — the test binary alone ran 10m43s, plus compile and link.
/// Each is ONE tool call that streams nothing, so a worktree run proving its work green is silent
/// for very nearly a 15-minute allowance (more on a loaded machine) and would be killed for working.
///
/// So 6, which is 30 minutes: comfortably past one full green gate and still finite. It is a bound,
/// not a measurement. An interactive run keeps the short one; somebody is watching it.
///
/// The wall clock is untouched, so an autonomous run still cannot exceed two hours, and money
/// still bounds a run that streams forever. What is given up is catching a wedged run in 15
/// minutes instead of 30.
///
/// Derived as a multiplier rather than given its own `Duration` for `run_timeout_for_mode`'s
/// reason: a test that shortens the deadline must still get a short one.
pub const AUTONOMOUS_PROGRESS_TIMEOUT_MULTIPLIER: u32 = 6;

/// How long a chat turn bound to a project root may go without a new stream event, as a multiple
/// of `progress_timeout`: 2 x 300 s = 10 min of silence. Derived rather than given its own
/// `Duration` so a test that shortens `progress_timeout` gets a short one.
pub const ROOTED_CHAT_PROGRESS_TIMEOUT_MULTIPLIER: u32 = 2;

/// The total ceiling of a chat turn bound to a project root, as a multiple of `run_timeout`:
/// 24 x 600 s = 4 h. A backstop only; silence is what catches a hung turn.
pub const ROOTED_CHAT_RUN_TIMEOUT_MULTIPLIER: u32 = 24;

/// Production default for how long a repository verification gate may run.
///
/// A gate is a subprocess over a repository the daemon does not control, so its deadline answers a
/// different question from how long the agent itself may run and must remain independently chosen.
///
/// Measured: `scripts/gates.sh core` (this project's `gate_command`) took 1015 seconds on a WARM
/// incremental build — fmt, clippy over all targets, then 3224 tests. A job runs it in a worktree
/// of its own, where cargo has nothing to reuse, so that is a floor.
///
/// A gate that outruns this deadline comes back `Errored`, and `job::item_state_from` puts
/// `gate_errored` deliberately outside the retry arithmetic — "a gate that would not run measured
/// nothing, so there is nothing to attempt again". So the item is over, as is every other item of
/// that job; the symptom is a night of `gate_errored` that reads like broken code.
///
/// 2700 seconds is 45 minutes: comfortably past 1015 with room for a cold worktree, and still
/// finite. It is bounded on the other side by `job::MAX_JOB_LIFETIME` (4 hours), which is the real
/// reason not to go higher.
pub const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(2700);

/// In-flight runs' abort handles, keyed by `runs.id`.
pub type RunHandles = Arc<Mutex<HashMap<i64, AbortHandle>>>;

/// In-flight steerable runs' turn channels, keyed by `runs.id`.
///
/// `LaterTurn` and not `String`: a turn arriving after the one a run was launched with can carry
/// pictures too, which is what lets a conversation keep its process when somebody pastes one.
pub type RunMessages = Arc<
    Mutex<HashMap<i64, tokio::sync::mpsc::UnboundedSender<crate::execution::runner::LaterTurn>>>,
>;

/// In-flight runs' transcripts as they fill, keyed by `runs.id`.
///
/// `run_events` is written ONCE, when a run ends (`runs::append_run_events` has two callers and both
/// are terminal), so nothing durable can be read while a run is working — the buffer behind this
/// handle is the only place its output exists in the meantime. The timeout branch relies on that to
/// salvage anything from a run the clock killed.
///
/// **Deliberately ephemeral.** A restarted daemon has no entry here for a run it did not start, and
/// a finished run is removed. Neither means the run produced nothing — the durable copy
/// (`runs.stdout`, `run_events`) is then the only one. A reader must not show an absent tail as an
/// empty transcript.
pub type RunTails = Arc<Mutex<HashMap<i64, Arc<Mutex<String>>>>>;

/// The email pillar's process-wide settings, resolved once at startup.
///
/// Grouped into one struct rather than spread across `AppState` because they are read together and
/// change together: this config is startup-time on purpose, so editing `~/.nucleos/email.yaml`
/// means restarting the daemon, never recompiling it.
/// `Debug` is written by hand rather than derived, and the test at the bottom of this file is what
/// keeps it that way — see `sidecar_token` below.
#[derive(Clone)]
pub struct EmailRuntime {
    /// False keeps every part of the pillar dormant — no polling, no triage, no digest.
    pub enabled: bool,
    /// Which triage classes are worth a notification. Empty means none, and that is a real setting.
    pub notify_classes: Vec<String>,
    pub digest_hour_utc: u8,
    pub retain_bodies_days: u8,
    /// The mailbox the sidecar collects from.
    ///
    /// Kept here so something can be ASKED which one it is: the shell reads the collection cursor
    /// per mailbox, and guessing `INBOX` reads empty (not wrong) for anyone collecting elsewhere.
    pub mailbox: String,
    /// The mailbox the user's own sent mail is read from, when one is configured.
    pub sent_mailbox: Option<String>,
    /// The IMAP host and account, for saying WHICH mailbox this is. Never the password: that comes
    /// from Credential Manager, is handed to the sidecar process, and is not in this struct to leak.
    pub host: String,
    /// The submission host, or empty when nobody has configured one.
    ///
    /// Read by the send route as the first of its two "this daemon is not in a position to send"
    /// checks. Empty is the shipped state and must stay a refusal rather than a fallback to `host`:
    /// the IMAP server is not the submission server often enough that guessing would either fail
    /// the login or hand the message to somebody else's machine.
    pub smtp_host: String,
    pub username: String,
    pub poll_interval_secs: u64,
    /// The directory a triage run works in, so it never inherits the daemon's.
    pub sandbox: std::path::PathBuf,
    /// Set once the hook barrier has been PROVEN at startup, and read by the triage loop before
    /// every batch.
    ///
    /// `enabled` alone is not enough to authorise reading mail into a prompt: the pillar's premise
    /// is that untrusted content never meets a tool, and an unverified barrier is not a barrier. The
    /// loop itself runs regardless, because it also owns retention — bodies already stored do not
    /// stop needing to expire because the barrier failed.
    pub armed: Arc<std::sync::atomic::AtomicBool>,
    /// The email sidecar's OWN key (`auth::Service::Email`), minted at startup — never the control
    /// token, and never `None` standing in for one.
    ///
    /// It lives here because the send route needs it at request time, and the alternative shapes
    /// are both worse: re-minting per request would rotate the key out from under a running
    /// sidecar, and reaching for `AppState::token` would hand the full daemon key to the one
    /// process this arrangement exists to keep it away from. `None` means minting failed or the
    /// pillar is off, and the route answers 503 — a deployment a person fixes, not a retry.
    ///
    /// Set once at startup and never mutated, like every other field here: this struct is read-only
    /// after `main.rs` builds it, which is why it can be shared behind an `Arc` without a lock.
    pub sidecar_token: Option<String>,
}

/// Describes everything except the one thing that must not be described.
///
/// Hand-written because `#[derive(Debug)]` on a struct holding a credential is a leak waiting for
/// its first `tracing::debug!(?state.email, …)` — and the person who writes that line will be
/// printing configuration, not a secret. Whether a key EXISTS is worth saying (it is the difference
/// between the two 503s this pillar can answer); what the key IS never is.
impl std::fmt::Debug for EmailRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EmailRuntime")
            .field("enabled", &self.enabled)
            .field("notify_classes", &self.notify_classes)
            .field("digest_hour_utc", &self.digest_hour_utc)
            .field("retain_bodies_days", &self.retain_bodies_days)
            .field("mailbox", &self.mailbox)
            .field("sent_mailbox", &self.sent_mailbox)
            .field("host", &self.host)
            .field("smtp_host", &self.smtp_host)
            .field("username", &self.username)
            .field("poll_interval_secs", &self.poll_interval_secs)
            .field("sandbox", &self.sandbox)
            .field("armed", &self.armed)
            .field(
                "sidecar_token",
                &self.sidecar_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Default for EmailRuntime {
    /// The pillar off, which is what every context that has not configured it should see —
    /// including every test that does not care about email.
    fn default() -> Self {
        Self {
            enabled: false,
            notify_classes: vec!["urgent".to_string()],
            digest_hour_utc: 7,
            retain_bodies_days: 14,
            mailbox: "INBOX".to_string(),
            sent_mailbox: None,
            host: String::new(),
            smtp_host: String::new(),
            username: String::new(),
            poll_interval_secs: 300,
            sandbox: std::path::PathBuf::new(),
            armed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sidecar_token: None,
        }
    }
}

impl EmailRuntime {
    /// `sidecar_token` is a parameter rather than something this reads from config, because it is
    /// not configuration: it is minted at startup against the database, and the only caller that
    /// can produce one is `main.rs`. Passing it in keeps this struct read-only afterwards.
    pub fn from_config(
        config: &crate::config::EmailConfig,
        sandbox: std::path::PathBuf,
        sidecar_token: Option<String>,
    ) -> Self {
        Self {
            enabled: config.enabled,
            notify_classes: config.notify_classes.clone(),
            digest_hour_utc: config.digest_hour_utc,
            retain_bodies_days: config.retain_bodies_days,
            mailbox: config.mailbox.clone(),
            sent_mailbox: config.sent_mailbox.clone(),
            host: config.host.clone(),
            smtp_host: config.smtp_host.clone(),
            username: config.username.clone(),
            poll_interval_secs: config.poll_interval_secs,
            sandbox,
            armed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sidecar_token,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub token: Token,
    pub pool: SqlitePool,
    pub runner: Arc<dyn CommandRunner>,
    /// Present only when startup proved a configured loopback model can hold the full local triage
    /// prompt. `None` preserves the CLI path, which is the feature's ship-dark default.
    pub triage_runner: Option<Arc<dyn CommandRunner>>,
    /// Why local triage is unavailable, when a local model WAS configured but could not be trusted.
    ///
    /// This is deliberately separate from `triage_runner` being `None`. `None` alone means "no local
    /// model configured", and that correctly falls back to the CLI — the ship-dark guarantee.
    /// `Some(reason)` means the operator ASKED for local inference and it could not be provided, and
    /// the whole reason they asked is that message bodies must not leave this machine. Falling back
    /// to the remote CLI there would violate that at exactly the moment nobody is watching, so triage
    /// stops instead and mail queues, the same way it already does for the kill switch and the budget.
    pub local_triage_disabled: Option<String>,
    /// The cheap model a background one-shot (today the rotation compactor) asks the runner for,
    /// resolved once at startup by `ModelsConfig::utility_model`. `None` keeps the runner's own.
    pub utility_model: Option<String>,
    /// The factory that builds the model answering a chat turn — the local one, the hosted one on
    /// OpenRouter, or a refusal — resolved per turn instead of two singletons baked at startup.
    ///
    /// "No route configured" is expressed as `Err(assistants::Refusal::RouteNotConfigured)` and is
    /// deliberately NOT wrapped in a second `Option`: that would be two ways to say the same thing.
    /// An untouched install gets `assistants::NoAssistants` (test doubles) or a
    /// `ConfiguredAssistants` whose routes are all unconfigured (production) — either way, every
    /// route refuses rather than falling through to the cloud CLI.
    ///
    /// The local route falls back to `runner` above when this refuses (every turn goes to `runner`
    /// by default). Unlike `triage_runner`, a failed probe here needs no separate "disabled" field
    /// and falls back instead of stopping — the two protect different things. Local triage exists
    /// so mail bodies do not leave, and falling back would defeat it. A local chat turn reads only
    /// the daemon's own state, so answering it in the cloud is not a leak the operator asked to
    /// prevent.
    ///
    /// The hosted route does NOT get that same fallback: every route that reads this field and gets
    /// a refusal for `Brain::OpenRouter` must refuse outright rather than fall through to the cloud
    /// CLI — see `assistant::NO_HOSTED_MODEL` for why a hosted turn does not get the fallback a
    /// local one does.
    pub assistants: std::sync::Arc<dyn crate::assistants::Assistants>,
    /// The folder a person arranges their files in, canonicalised once at startup so every
    /// containment check compares against a path the filesystem has already resolved.
    ///
    /// It belongs to the daemon rather than to the mail pillar: the Files tab writes here with the
    /// pillar off, and a team's workspace is a folder under this root that its own loop creates and
    /// collects.
    ///
    /// `None` means startup could not make the directory, and every route beneath it answers 503
    /// (`http::files_root`). An `Option` rather than the empty path: "no folder" and "the folder at
    /// the empty path" are different facts.
    pub files_root: Option<std::path::PathBuf>,
    /// Where a delete under `files_root` puts what it removed: a sibling of the root, never inside
    /// it, so no route over the root can reach it (`files::trash_for`). Canonicalised once at
    /// startup like the root, for the same reason.
    ///
    /// `None` means startup could not make it, and `DELETE /files` then answers 503 like every
    /// other route with no folder to work in — a delete never falls back to removing for good,
    /// because "the trash is unavailable" must not turn into the one act nobody can undo.
    pub files_trash: Option<std::path::PathBuf>,
    /// Where this machine keeps its workflow bundles, resolved once at startup.
    ///
    /// The same shape as `files_root` above: a machine-wide path resolved once, not per request, and
    /// `None` is a real state — a machine with no home directory has nowhere for a library — where
    /// every route beneath it answers 503 rather than showing an empty shelf, which would read as
    /// "you have installed nothing".
    ///
    /// A field and not `workflows::library_root()` called inline, so a test can point the library
    /// somewhere else. An environment variable is process-global: two tests setting it would race,
    /// and `set_var` is `unsafe` in this edition for exactly that reason.
    pub workflow_library: Option<std::path::PathBuf>,
    /// The directory every row in [`crate::machine_config`] is relative to — `~/.nucleos/`, from
    /// [`crate::machine_config::root`], resolved once at startup and the same one `main.rs` loaded
    /// every settings file from.
    ///
    /// A FIELD rather than `machine_config::root()` called inline, for the reason given for
    /// `workflow_library` above: a test must be able to point it elsewhere instead of racing on an
    /// environment variable or writing into a real home directory.
    ///
    /// `None` means this machine has no home directory: a route that needs a project's state
    /// directory refuses (`no_machine_root`) rather than guessing at a root. It is also what the
    /// test state carries, so the hundreds of tests that never touch these routes need no directory
    /// to exist.
    pub machine_config_root: Option<std::path::PathBuf>,
    /// Kept so struct literals elsewhere keep compiling.
    pub startup_config: (),
    /// Where this machine's credentials live.
    ///
    /// A trait object for the reason `runner` and `assistants` are: there is no fake backend for
    /// `keyring`, so a route that wrote a secret through the free functions would be a route only
    /// a real desktop could test — and its refusals, which are the whole of its contract, would be
    /// asserted by nobody. Production gets `secrets::OsCredentialStore`.
    ///
    /// The trait cannot READ a secret back, only answer whether one is set. See its own doc.
    pub secrets: std::sync::Arc<dyn crate::secrets::SecretStore>,
    /// Read-only after startup, so it is shared rather than copied per clone of the state.
    pub email: Arc<EmailRuntime>,
    /// The voice pillar's settings, its transcriber and its HTTP client, resolved once at startup.
    ///
    /// One field rather than three because they are read together and switched on together, and
    /// because `VoiceRuntime::default()` means "off" — which is what keeps every test that does not
    /// care about voice from having to know it exists. Same reasoning as `email` above.
    pub voice: Arc<crate::integrations::voice::VoiceRuntime>,
    /// The web pillar: the trust allowlist, retention, and the client for the sidecar that is the
    /// only process here allowed to open a connection off this machine.
    pub web: Arc<crate::integrations::web::WebRuntime>,
    /// The quota pillar: the client for the sidecar that reads how much of each assistant's usage
    /// limit is gone.
    ///
    /// No token of any provider is here, by design. The sidecar reads Claude Code's own credential
    /// file at the point of use and hands back a fraction, so the one secret on this path is the
    /// daemon's bearer for its own sidecar. It is still a secret, so `QuotaClient` carries a `Debug`
    /// guard of the same kind — see `quota/client.rs`. A leak here opens the sidecar, never the
    /// vendor.
    pub quota: Arc<crate::quota::QuotaRuntime>,
    /// The autopilot's judge, its occupant and its four permits. Built once at startup;
    /// `runs.judge` decides per run whether it is asked at all.
    pub judge: Arc<crate::judge::JudgeRuntime>,
    /// The browser pillar: whether it is on, and the client for the process that drives Chromium.
    ///
    /// The site lists are deliberately NOT here. They live in `browser_sites` and are read per
    /// request, because a list cached in the runtime would keep admitting a host somebody revoked —
    /// and the revocation screen would report success while the profile went on loading it.
    pub browser: Arc<crate::browser::BrowserRuntime>,
    /// The GitHub pillar: whether it is on, and the two lists deciding what runs without asking.
    ///
    /// The POLICY is here and not read per request, and that is the opposite choice from `browser`'s
    /// site lists a few lines up — for the reason `classifier.rs` gives about its fourth argument. A
    /// policy re-read per call is a policy a run could change in the middle of itself, and the hook
    /// and the resume would then answer differently about one command line.
    pub github: Arc<crate::integrations::github::GithubRuntime>,
    /// The calendar's settings — the default zone and the window a proposal may land in.
    ///
    /// Same shape and same reasoning as `email` and `voice` above: read together, changed together,
    /// and a `Default` that means "UTC, ordinary office hours" so no test that ignores calendars
    /// has to know this field exists.
    pub calendar: Arc<crate::integrations::calendar::CalendarRuntime>,
    /// The council: the roster, the per-seat clock, and the scoped key its seats reach the daemon
    /// with. `Default` means there is no council, which is the shipped state.
    pub council: Arc<crate::council::CouncilRuntime>,
    /// The channel hub: per-channel configs, long-poll wakers and presence. `Default` is the inert
    /// hub, which is what every test state carries.
    pub channels: Arc<crate::channels::ChannelsRuntime>,
    /// In-flight runs' abort handles, keyed by `runs.id`. Inserted when a run's task spawns
    /// (`runs::create_run`), removed when it completes/times out/is cancelled.
    pub run_handles: RunHandles,
    /// In-flight steerable runs' turn channels, keyed by `runs.id`. Inserted when a run that opted
    /// in spawns (`runs::spawn_run`), removed beside the abort handle when its task ends, so the two
    /// maps never disagree about which runs are still listening.
    ///
    /// Carries the caller's text, not the CLI's wire format: framing a turn is `runner.rs`'s job, so
    /// the receiving end wraps it. An entry here is plumbing and never permission —
    /// `http::post_run_message` decides on the run's own recorded facts and only then looks for the
    /// channel.
    pub run_messages: RunMessages,
    /// In-flight runs' transcripts as they fill, keyed by `runs.id`. Inserted beside the abort
    /// handle when a run's task spawns, removed beside it when the task ends — the three maps are
    /// populated and drained together so none of them can outlive the run it describes.
    pub run_tails: RunTails,
    /// The live fleet tree's hub: built on first use, stopped when the last
    /// client leaves. `Default` is inert, which is what every test that ignores it gets.
    pub fleet: Arc<LateSlot>,
    /// How the lib starts an assistant turn (voice, the browser panel): the assistant lives in
    /// `nucleos-app`, so the daemon puts its [`crate::assistant_types::Turns`] here at startup.
    /// `Default` is empty, and a caller that finds it so reports the turn as not wired.
    pub turns: Arc<LateSlot>,
    /// Maximum silence between streamed events; independent of the total wall-clock run timeout.
    pub progress_timeout: Duration,
    pub run_timeout: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A credential this struct holds must not be published by the act of describing the struct.
    ///
    /// `EmailRuntime` is reached from `AppState`, which every handler is handed — so a
    /// `tracing::debug!(?state.email, ...)` would put the sidecar's key in a log file. The IMAP
    /// password is kept out of this struct entirely (see the `host` field's comment); the sidecar's
    /// own token cannot be, because the send route needs it at request time. So it sits under a
    /// `Debug` that refuses to print it, and this test stops a later `#[derive(Debug)]` undoing that.
    #[test]
    fn the_debug_of_the_email_runtime_does_not_carry_the_sidecar_token() {
        const TOKEN: &str = "super-secret-token-xyz";

        let runtime = EmailRuntime {
            smtp_host: "smtp.example.com".to_string(),
            sidecar_token: Some(TOKEN.into()),
            ..EmailRuntime::default()
        };

        let described = format!("{runtime:?}");
        assert!(
            !described.contains(TOKEN),
            "the sidecar's key is in the debug output: {described}"
        );
        // The struct must still be describable — redacting a secret is not an excuse to say nothing,
        // because a Debug that shows nothing is one nobody uses and everybody works around.
        assert!(
            described.contains("smtp.example.com"),
            "the rest of the configuration must still be readable: {described}"
        );
    }
}
