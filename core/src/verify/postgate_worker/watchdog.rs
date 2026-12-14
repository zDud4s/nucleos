//! The post-merge gate's watchdog and the hard cap on its idle hold.
//!
//! `postgate_idle_command` (typically `python scripts/heavy.py idle`) holds the start of a NEW batch
//! gate while it answers anything but 0. A probe that never answers idle (heavy.py counts the
//! pinned `hold-worktree` slots of interactive sessions as busy) held the gate for ever, so the
//! hold is capped: [`hold_cap`] after the first refusal of an episode the gate starts anyway, the
//! reason is logged, and the owner is told.
//!
//! The watchdog tells the owner (`channels::owner_notice::notify_owner`), once per incident, when
//! the gate was held or unfinished for longer than the cap, or master has been red for more than
//! [`RED_ALERT_AFTER`] with nothing in flight. It runs inside `run_correction_loop`, the only
//! postgate loop that holds an `AppState`. Episode clocks live in memory: a restart restarts them.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::state::AppState;

/// The default cap on one idle-hold episode, in minutes.
pub const DEFAULT_HOLD_CAP_MINS: u64 = 30;
/// Environment override of the cap, in minutes (0 or unparsable: the default). The typed rules key
/// is a follow-up (`config.rs` is not this change's).
const HOLD_CAP_ENV: &str = "NUCLEOS_POSTGATE_HOLD_CAP_MINS";
/// Master red for longer than this, with no gate, probe or revert in flight, is told to the owner.
pub const RED_ALERT_AFTER: Duration = Duration::from_secs(60 * 60);

/// The hold cap as configured now.
pub fn hold_cap() -> Duration {
    let mins = std::env::var(HOLD_CAP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|m| *m > 0)
        .unwrap_or(DEFAULT_HOLD_CAP_MINS);
    Duration::from_secs(mins * 60)
}

/// What the watchdog saw of one project's `postgate_state` row.
#[derive(Debug, Clone, Default)]
pub struct Observed {
    pub project_id: String,
    /// A hold is recorded (`held_note`).
    pub held: bool,
    pub running_sha: Option<String>,
    /// Seconds since the running gate started.
    pub running_age_secs: Option<u64>,
    pub red_since_sha: Option<String>,
    /// A probe or a revert is in flight.
    pub handling: bool,
}

/// Episode clocks, the incidents already told, and cap hits not yet told.
#[derive(Default)]
pub struct Watch {
    since: HashMap<(String, &'static str), (Instant, u64)>,
    told: HashSet<String>,
    next_id: u64,
    cap_hits: Vec<String>,
    /// Projects whose current gate ran under a machine that was not idle (the hold gave up at its
    /// cap) or overran the cap: a red from it proves nothing about the commit.
    tainted: HashSet<String>,
}

impl Watch {
    /// How long the `kind` episode of `project` has lasted; starts it when `active` and not yet
    /// running, ends it (and forgets what was told about it) when not `active`.
    fn touch(
        &mut self,
        project: &str,
        kind: &'static str,
        active: bool,
        now: Instant,
    ) -> Option<(Duration, u64)> {
        let key = (project.to_owned(), kind);
        if !active {
            self.since.remove(&key);
            let prefix = format!("{kind}:{project}:");
            self.told.retain(|t| !t.starts_with(&prefix));
            return None;
        }
        if !self.since.contains_key(&key) {
            self.next_id += 1;
            self.since.insert(key.clone(), (now, self.next_id));
        }
        let (start, id) = self.since[&key];
        Some((now.saturating_duration_since(start), id))
    }

    /// Whether the idle hold of `project` has outlived `cap`. `blocked` is "the idle command just
    /// refused". At the cap the episode is closed (the next refusal starts a fresh one) and the hit
    /// is queued for the owner; `true` means start the gate anyway.
    pub fn hold_exceeded(
        &mut self,
        project: &str,
        blocked: bool,
        cap: Duration,
        now: Instant,
    ) -> bool {
        let Some((age, _)) = self.touch(project, "idle", blocked, now) else {
            return false;
        };
        if age < cap {
            return false;
        }
        self.touch(project, "idle", false, now);
        self.cap_hits.push(project.to_owned());
        self.tainted.insert(project.to_owned());
        true
    }

    /// Whether the gate of `project` ran after the hold gave up or past the watchdog cap.
    pub fn is_tainted(&self, project: &str) -> bool {
        self.tainted.contains(project)
    }

    /// Forgets the taint of `project`: its gate settled (green) or its red was reported.
    pub fn clear_taint(&mut self, project: &str) {
        self.tainted.remove(project);
    }

    /// The owner notices due for `obs`, each at most once per incident.
    pub fn observe(&mut self, obs: &Observed, cap: Duration, now: Instant) -> Vec<String> {
        let p = obs.project_id.as_str();
        let mut out = Vec::new();
        let held = self.touch(p, "held", obs.held, now);
        if let Some((age, id)) = held
            && age >= cap
            && self.told.insert(format!("held:{p}:{id}"))
        {
            out.push(format!(
                "The post-merge gate of {p} has been held for {} min (cap {} min).",
                age.as_secs() / 60,
                cap.as_secs() / 60
            ));
        }
        let unfinished = obs.running_sha.is_some();
        self.touch(p, "run", unfinished, now);
        if let (Some(sha), Some(age)) = (obs.running_sha.as_deref(), obs.running_age_secs)
            && Duration::from_secs(age) >= cap
            && self.told.insert(format!("run:{p}:{sha}"))
        {
            self.tainted.insert(p.to_owned());
            out.push(format!(
                "The post-merge gate of {p} on {} has not finished after {} min (cap {} min).",
                &sha[..sha.len().min(10)],
                age / 60,
                cap.as_secs() / 60
            ));
        }
        let red = obs.red_since_sha.is_some() && obs.running_sha.is_none() && !obs.handling;
        let red_for = self.touch(p, "red", red, now);
        if let (Some((age, _)), Some(since)) = (red_for, obs.red_since_sha.as_deref())
            && age >= RED_ALERT_AFTER
            && self.told.insert(format!("red:{p}:{since}"))
        {
            out.push(format!(
                "Master of {p} has been red for {} min since {}, and no gate is in flight.",
                age.as_secs() / 60,
                &since[..since.len().min(10)]
            ));
        }
        out
    }

    /// Takes the cap hits queued by [`Self::hold_exceeded`], as notice texts.
    pub fn take_cap_hits(&mut self) -> Vec<String> {
        std::mem::take(&mut self.cap_hits)
            .into_iter()
            .map(|p| {
                format!(
                    "The post-merge gate of {p} was held by the idle command for the whole cap and \
                     started anyway."
                )
            })
            .collect()
    }
}

static WATCH: LazyLock<Mutex<Watch>> = LazyLock::new(|| Mutex::new(Watch::default()));

fn watch() -> std::sync::MutexGuard<'static, Watch> {
    WATCH.lock().unwrap_or_else(PoisonError::into_inner)
}

/// [`Watch::hold_exceeded`] on the process-wide clocks, for `batch_hold`.
pub fn idle_hold_exceeded(project: &str, blocked: bool) -> bool {
    watch().hold_exceeded(project, blocked, hold_cap(), Instant::now())
}

/// Whether the gate of `project` is tainted (see [`Watch::is_tainted`]).
pub fn gate_tainted(project: &str) -> bool {
    watch().is_tainted(project)
}

/// Clears the taint of `project` on the process-wide clocks.
pub fn clear_gate_taint(project: &str) {
    watch().clear_taint(project);
}

/// Test seam: marks the gate of `project` as tainted.
#[cfg(test)]
pub(super) fn taint_gate(project: &str) {
    watch().tainted.insert(project.to_owned());
}

/// Test seam: makes the idle episode of `project` as old as `age`.
#[cfg(test)]
pub(super) fn backdate_idle_episode(project: &str, age: Duration) {
    let mut w = watch();
    let now = Instant::now();
    w.touch(project, "idle", true, now);
    let key = (project.to_owned(), "idle");
    if let Some(entry) = w.since.get_mut(&key) {
        entry.0 = now.checked_sub(age).unwrap_or(now);
    }
}

type Row = (
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// One watchdog pass: reads every project's gate row, tells the owner what is due.
pub async fn watchdog_pass(state: &AppState) {
    let rows: Vec<Row> = match sqlx::query_as(
        "SELECT project_id, held_note, running_sha, \
                CAST((julianday('now') - julianday(running_started_at)) * 86400 AS INTEGER), \
                red_since_sha, probe_sha, revert_request_id \
         FROM postgate_state",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "postgate watchdog: cannot read the gate state");
            return;
        }
    };
    let cap = hold_cap();
    let now = Instant::now();
    let mut notices = Vec::new();
    {
        let mut watch = watch();
        for (project_id, held, running_sha, age, red_since_sha, probe, revert) in rows {
            let obs = Observed {
                project_id,
                held: held.is_some(),
                running_sha,
                running_age_secs: age.map(|a| a.max(0) as u64),
                red_since_sha,
                handling: probe.is_some() || revert.is_some(),
            };
            notices.extend(watch.observe(&obs, cap, now));
        }
        notices.extend(watch.take_cap_hits());
    }
    for text in notices {
        tracing::warn!(notice = %text, "postgate watchdog");
        if let Err(error) = notify_owner(state, text).await {
            tracing::warn!(%error, "postgate watchdog: could not tell the owner");
        }
    }
}

/// Enqueues `text` to the primary channel's home conversation; with no destination the owner
/// sees it in the app only. `channels::owner_notice::notify_owner` does the same, but it compiles
/// in the app crate, above this one.
async fn notify_owner(state: &crate::state::AppState, text: String) -> sqlx::Result<bool> {
    use crate::channels::{access, contract, outbox};

    let Some(primary) = access::primary(&state.pool).await? else {
        return Ok(false);
    };
    let Some(home) = access::home_conversation(&state.pool, primary).await? else {
        return Ok(false);
    };
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    outbox::enqueue(
        &mut tx,
        &contract::ConversationKey::new(primary, home),
        outbox::NewAction::Send {
            reply_to: None,
            parts: vec![contract::OutPart::Text { text }],
            buttons: None,
            silent: false,
        },
        outbox::Class::Notification,
        None,
        chrono::Utc::now(),
    )
    .await?;
    tx.commit().await?;
    outbox::wake(state, primary);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(30 * 60);

    fn at(base: Instant, mins: u64) -> Instant {
        base + Duration::from_secs(mins * 60)
    }

    #[test]
    fn a_gate_started_at_the_hold_cap_or_overrunning_the_cap_taints_the_project() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        assert!(!w.hold_exceeded("p", true, CAP, t0));
        assert!(!w.is_tainted("p"));
        assert!(w.hold_exceeded("p", true, CAP, at(t0, 30)));
        assert!(w.is_tainted("p"));
        assert!(!w.is_tainted("other"));
        w.clear_taint("p");
        assert!(!w.is_tainted("p"));

        let obs = Observed {
            project_id: "q".to_owned(),
            held: false,
            running_sha: Some("abcdef0123456789".to_owned()),
            running_age_secs: Some(CAP.as_secs() - 1),
            red_since_sha: None,
            handling: false,
        };
        assert!(w.observe(&obs, CAP, t0).is_empty());
        assert!(!w.is_tainted("q"));
        let late = Observed {
            running_age_secs: Some(CAP.as_secs()),
            ..obs
        };
        assert_eq!(w.observe(&late, CAP, at(t0, 31)).len(), 1);
        assert!(w.is_tainted("q"));
    }

    #[test]
    fn the_idle_hold_gives_way_at_the_cap_and_starts_a_fresh_episode() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        assert!(!w.hold_exceeded("p", true, CAP, t0));
        assert!(!w.hold_exceeded("p", true, CAP, at(t0, 29)));
        assert!(w.hold_exceeded("p", true, CAP, at(t0, 30)));
        // The episode closed: the next refusal holds again, for a new cap.
        assert!(!w.hold_exceeded("p", true, CAP, at(t0, 31)));
        assert_eq!(w.take_cap_hits().len(), 1);
        assert!(w.take_cap_hits().is_empty());
    }

    #[test]
    fn an_idle_answer_ends_the_episode() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        assert!(!w.hold_exceeded("p", true, CAP, t0));
        assert!(!w.hold_exceeded("p", false, CAP, at(t0, 20)));
        assert!(
            !w.hold_exceeded("p", true, CAP, at(t0, 40)),
            "a new episode"
        );
    }

    #[test]
    fn a_long_hold_is_told_once_per_incident() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        let obs = Observed {
            project_id: "p".into(),
            held: true,
            ..Observed::default()
        };
        assert!(w.observe(&obs, CAP, t0).is_empty());
        assert_eq!(w.observe(&obs, CAP, at(t0, 31)).len(), 1);
        assert!(w.observe(&obs, CAP, at(t0, 40)).is_empty(), "deduplicated");
        let released = Observed {
            project_id: "p".into(),
            ..Observed::default()
        };
        assert!(w.observe(&released, CAP, at(t0, 41)).is_empty());
        assert!(w.observe(&obs, CAP, at(t0, 42)).is_empty());
        assert_eq!(w.observe(&obs, CAP, at(t0, 80)).len(), 1, "a new incident");
    }

    #[test]
    fn an_unfinished_gate_past_the_cap_is_told_once() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        let mut obs = Observed {
            project_id: "p".into(),
            running_sha: Some("abcdef0123456789".into()),
            running_age_secs: Some(10 * 60),
            ..Observed::default()
        };
        assert!(w.observe(&obs, CAP, t0).is_empty());
        obs.running_age_secs = Some(31 * 60);
        assert_eq!(w.observe(&obs, CAP, t0).len(), 1);
        assert!(w.observe(&obs, CAP, t0).is_empty());
    }

    #[test]
    fn red_for_an_hour_with_nothing_in_flight_is_told_once() {
        let mut w = Watch::default();
        let t0 = Instant::now();
        let mut obs = Observed {
            project_id: "p".into(),
            red_since_sha: Some("deadbeef00".into()),
            ..Observed::default()
        };
        assert!(w.observe(&obs, CAP, t0).is_empty());
        assert!(w.observe(&obs, CAP, at(t0, 59)).is_empty());
        assert_eq!(w.observe(&obs, CAP, at(t0, 61)).len(), 1);
        assert!(w.observe(&obs, CAP, at(t0, 90)).is_empty());
        // A revert in flight is handling, not neglect: the clock restarts.
        obs.handling = true;
        assert!(w.observe(&obs, CAP, at(t0, 200)).is_empty());
    }

    #[test]
    fn the_cap_defaults_to_thirty_minutes() {
        assert_eq!(DEFAULT_HOLD_CAP_MINS, 30);
        assert_eq!(
            Duration::from_secs(DEFAULT_HOLD_CAP_MINS * 60),
            Duration::from_secs(1800)
        );
    }
}
