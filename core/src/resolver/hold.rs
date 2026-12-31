//! Why the resolver is deliberately not starting resolutions, and the log of when that begins and
//! ends.

use super::{SwitchReading, read_switch};
use crate::state::AppState;

/// Why the resolver is deliberately not starting resolutions: a state somebody chose or a budget
/// that ran out, as opposed to a project that is merely full.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hold {
    KillSwitch,
    KillSwitchUnreadable(String),
    Budget(String),
}

impl Hold {
    fn reason(&self) -> String {
        match self {
            Hold::KillSwitch => "the kill switch is engaged".to_owned(),
            Hold::KillSwitchUnreadable(error) => {
                format!("the kill switch could not be read ({error})")
            }
            Hold::Budget(reason) => format!("the budget is exhausted ({reason})"),
        }
    }
}

/// The checks `launch_once` makes before it looks for a conflict, shared with
/// [`held_reason`] so the tree's grace never disagrees with the launcher about what holds it.
pub(super) async fn launch_hold(state: &AppState) -> Option<Hold> {
    // The emergency stop, and it has no exemptions — `runs::create_run` makes the same argument at
    // its own door. Fails closed: a switch that cannot be read stops runs rather than starting them.
    match read_switch(crate::governance::autopilot::kill_switch_engaged(&state.pool).await) {
        SwitchReading::Clear => {}
        SwitchReading::Engaged => return Some(Hold::KillSwitch),
        SwitchReading::Unreadable(error) => return Some(Hold::KillSwitchUnreadable(error)),
    }
    // A resolution costs an agent, so it is spend, and spend is what the budget governs.
    //
    // **The WIP limit and the attention brake are deliberately NOT consulted here**, and the
    // difference is worth stating because they sit next to the budget in every other loop. Both pace
    // work the daemon is proposing to START — a scheduled rule, a repo trigger. A
    // resolution starts nothing: it finishes something already in flight, whose branch is written,
    // whose merge was asked for, and which is stuck until somebody clears the conflict. Deferring it
    // for a busy project would leave that work stranded precisely when the project is busy enough
    // for the conflict to matter.
    if let crate::governance::budget::BudgetDecision::Pause { reason, .. } =
        crate::quota::permits_new_run(state, chrono::Utc::now()).await
    {
        return Some(Hold::Budget(reason));
    }
    None
}

/// The last hold `note_hold` logged, so a hold that lasts hours says so once and not every tick.
static LAST_HOLD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// When `launch_once` last saw the account limit refuse a resolution run. The limit is decided
/// inside `create_run`, so this is the only record of it a tree can read.
static ACCOUNT_LIMIT_SEEN: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// How long an account-limit sighting keeps counting as a hold: a few ticks, so a stopped loop
/// does not hold a landing for ever.
const ACCOUNT_LIMIT_FRESH: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Logs the start and the end of a hold, and nothing in between.
pub(super) fn note_hold(hold: Option<&Hold>) {
    note_hold_reason(hold.map(Hold::reason));
}

fn note_hold_reason(reason: Option<String>) {
    let mut last = LAST_HOLD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if *last == reason {
        return;
    }
    match &reason {
        Some(reason) => tracing::warn!(
            %reason,
            "resolver: no conflict resolution will start while this holds"
        ),
        None => tracing::info!("resolver: no longer held; conflict resolutions can start again"),
    }
    *last = reason;
}

/// Why the resolver is deliberately held right now (kill switch, budget, account limit), or `None`
/// when it is free. A tree waiting on the resolver does not spend its grace while this is `Some`:
/// the resolver did not decline the conflict, it was not allowed to look at it.
pub(crate) async fn held_reason(state: &AppState) -> Option<String> {
    if let Some(hold) = launch_hold(state).await {
        return Some(hold.reason());
    }
    let seen = *ACCOUNT_LIMIT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if seen.is_some_and(|seen| seen.elapsed() < ACCOUNT_LIMIT_FRESH) {
        return Some("the account limit holds new claude runs".to_owned());
    }
    // The sighting above dies with the process. The brake `create_run` consults keeps its pause in
    // `schema_meta`, so a restart during a limit still finds it. A resolution always launches claude.
    stored_pause(&state.pool, chrono::Utc::now()).await
}

/// The reason the stored claude-run pause (plan limit or failure breaker) still holds at `now`.
/// A database error reads as no pause: the brake itself fails open the same way.
pub(super) async fn stored_pause(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let until = crate::execution::runs::limit_brake::paused_until(pool)
        .await
        .ok()
        .flatten()
        .filter(|until| *until > now)?;
    Some(format!(
        "the account limit holds new claude runs until {}",
        until.to_rfc3339()
    ))
}

/// Records whether the last launch attempt was refused by the account limit.
pub(super) fn note_account_limit(seen: bool) {
    *ACCOUNT_LIMIT_SEEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = seen.then(std::time::Instant::now);
}
