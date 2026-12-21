//! The one autonomy ladder behind every retry limit of the tree driver.
//!
//! Each site persists its own count and asks this module what comes next:
//!
//! 1. retry, after a backoff of minutes where the site has a way to wait ([`Step::Retry`]);
//! 2. once the kind's cap of retries is spent, one fresh "diagnose and decide" run
//!    ([`Step::Diagnose`]): the node is started again with the evidence of the failures (a rescue
//!    run, see `rescue::attempt`), and what it does is applied as the answer;
//! 3. only after that run was spent too, park ([`Step::Park`]): the owner is asked.
//!
//! A site that has no agent to start for its kind (a gate that measured nothing, a landing, a
//! relaunch that cannot even spawn) treats [`Step::Diagnose`] as a park.
//!
//! ## The limits are the project's (spec "Decidido" / "Migração")
//!
//! The numbers live in the `autonomy:` section of `<project root>/.nucleos/workflow/speed.yaml`,
//! read at runtime by [`AutonomyLimits::load`]; a missing file, a missing key or a mistyped value
//! falls back to the spec's defaults ([`AutonomyLimits::default`]). Each key keeps the meaning of
//! the old constant it is named after: `fix_cap`, `died_cap` and `wrapped_cap` count retries;
//! `failure_cap`, `conflict_attempts`, `gate_attempts` and `land_attempts` count attempts, so their
//! ladder retries are the value minus one; `rescues` is the diagnose runs per allowance;
//! `transient_cap` bounds the `wrap` TRANSIENT chain; `backoff_minutes` is the wait schedule of the
//! failure kinds, its last value repeating. Writing the old values back (FIX 2, DIED 2, WRAPPED 3,
//! FAILURE 2, CONFLICT 2, GATE 3, LAND 3, rescues 1) restores the old limits.
//!
//! The free [`retry_cap`], [`backoff`] and [`next_step`] are the same rules over the defaults: the
//! const callers (`retry::GATE_ATTEMPTS` / `LAND_ATTEMPTS`, the test constants of `driver` and
//! `watchdog`) still compile against them. `wrap` and `rescue` already read the project's limits.
//! The later branches switch their callers the same way: load
//! `AutonomyLimits::load(&job.manifest.project_root)` once per tick of the job, then call
//! `limits.next_step(kind, spent)` where they call `ladder::next_step(kind, spent)` today, and
//! `limits.retry_cap(kind)` (plus one for an attempt count) where they read a const (w5-driver: FIX,
//! CONFLICT, the final fix; w5-gate-retry: `retry.rs` GATE / LAND; w5-conductor: `watchdog`,
//! `merge_recovery`, `stalled`). Only then may the const fallbacks be dropped.
//!
//! ## The timed facts of a branch
//!
//! A branch keeps in its manifest each gate fix with its `k/N` (`fix_attempts`, `fix_cap`) and the
//! rescue run (`rescue`). A caller that already holds the job's lock stamps its own copy of the job
//! ([`stamp_fix`], [`stamp_rescue`]) and writes it with `store::update`. `wrap` holds neither, so it
//! goes through [`record_rescue`], which takes the lock and loads the job itself.

use std::path::Path;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};

use super::http::job_lock;
use super::model::{FixAttempt, Rescue};
use super::store::{self, TreeJob};
use crate::state::AppState;

/// Which limit is being spent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// Relaunches that follow a `handoff` report (`wrap`).
    Wrapped,
    /// Relaunches of a run that died without a report (`wrap`).
    Died,
    /// Failed relaunches of a node in a row (`watchdog`).
    WatchdogFailure,
    /// Relaunches that follow a red gate (`driver`).
    Fix,
    /// Merge requests the conflict resolver is given (`driver`).
    Conflict,
    /// Fix runs of the integrated tip after the final verify went red (`final_verify`).
    FinalFix,
    /// The diagnose run itself: no retries, one run per allowance (`rescue`).
    Rescue,
    /// Gates of a branch in a row that measured nothing (`retry`).
    Gate,
    /// Landings of a job that failed in the queue or were refused (`retry`).
    Land,
    /// The accumulated wait of a gate starved by infrastructure: a time cap, not a count.
    GateLoadWait,
    /// Merges of a branch the queue refused for a passing cause: a lock, a fetch, the queue itself
    /// (`merge_recovery`).
    Merge,
    /// Detections of a tree that stood still with nothing running and nobody asked (`stalled`).
    Stalled,
}

/// How long a starved gate may wait in total before it leaves rung 1.
pub(super) const LOAD_CAP_SECS: i64 = 6 * 3600;

/// What a site has already spent of one kind since the owner's last answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Spent {
    /// Retries already made after the first failure.
    pub retries: i64,
    /// Seconds already waited (only [`Kind::GateLoadWait`] reads it).
    pub waited_secs: i64,
    /// Whether the diagnose run of this allowance was already spent.
    pub diagnosed: bool,
}

/// What a site does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// Try again once `after` has passed.
    Retry { after: Duration },
    /// Start the one diagnose-and-decide run.
    Diagnose,
    /// Ask the owner.
    Park,
}

/// The spec's wait schedule of the failure kinds, in minutes; the last value repeats.
pub(super) const DEFAULT_BACKOFF_MINUTES: [u64; 5] = [1, 5, 15, 30, 60];

/// The retries of `Merge` and `Stalled`, which have no key of their own in `speed.yaml`.
const UNKEYED_RETRIES: i64 = 4;

/// The autonomy limits of one project: the `autonomy:` section of its `speed.yaml` over the spec's
/// defaults. Each field keeps the meaning of the old constant it is named after (module doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AutonomyLimits {
    /// Relaunches after a red gate (retries): `Kind::Fix` and `Kind::FinalFix`.
    pub fix_cap: i64,
    /// Relaunches of a run that died without a report (retries): `Kind::Died`.
    pub died_cap: i64,
    /// Relaunches after a `handoff` report (retries): `Kind::Wrapped`.
    pub wrapped_cap: i64,
    /// Failed relaunches in a row before the park (attempts): `Kind::WatchdogFailure`.
    pub failure_cap: i64,
    /// Merge requests given to the conflict resolver (attempts): `Kind::Conflict`.
    pub conflict_attempts: i64,
    /// Gates in a row that measured nothing (attempts): `Kind::Gate`.
    pub gate_attempts: i64,
    /// Landings of a job (attempts): `Kind::Land`.
    pub land_attempts: i64,
    /// Diagnose runs per allowance: `Kind::Rescue`.
    pub rescues: i64,
    /// Relaunches of the `wrap` TRANSIENT chain (an API error, an overload, a rate limit).
    pub transient_cap: i64,
    /// The wait schedule of `Died`, `Gate` and `Merge`, in minutes; the last value repeats.
    pub backoff_minutes: Vec<u64>,
    /// Minutes a tree may stand still (nothing runs, nobody is asked) before it counts as stalled
    /// (B8): `stalled.rs`.
    pub stalled_minutes: i64,
    /// Handoff continuations a node may chain before its next handoff parks with a question (B7).
    pub max_handoffs: i64,
}

impl Default for AutonomyLimits {
    fn default() -> Self {
        Self {
            fix_cap: 4,
            died_cap: 4,
            wrapped_cap: 4,
            failure_cap: 4,
            conflict_attempts: 4,
            gate_attempts: 5,
            land_attempts: 5,
            rescues: 2,
            transient_cap: 16,
            backoff_minutes: DEFAULT_BACKOFF_MINUTES.to_vec(),
            stalled_minutes: 30,
            max_handoffs: 3,
        }
    }
}

impl AutonomyLimits {
    /// The `autonomy:` mapping of a `speed.yaml` text over the defaults. A missing or mistyped key
    /// keeps its default; so does a count below its floor (0 for retries, 1 for attempts) and a
    /// schedule that is empty or holds anything but non-negative integers.
    pub fn from_yaml(text: &str) -> Self {
        let defaults = Self::default();
        let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
            return defaults;
        };
        let Some(section) = doc.get("autonomy") else {
            return defaults;
        };
        let number = |key: &str, floor: i64, default: i64| {
            section
                .get(key)
                .and_then(serde_yaml::Value::as_i64)
                .filter(|v| *v >= floor)
                .unwrap_or(default)
        };
        let backoff_minutes = section
            .get("backoff_minutes")
            .and_then(serde_yaml::Value::as_sequence)
            .and_then(|items| {
                items
                    .iter()
                    .map(serde_yaml::Value::as_u64)
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|minutes| !minutes.is_empty())
            .unwrap_or_else(|| defaults.backoff_minutes.clone());
        Self {
            fix_cap: number("fix_cap", 0, defaults.fix_cap),
            died_cap: number("died_cap", 0, defaults.died_cap),
            wrapped_cap: number("wrapped_cap", 0, defaults.wrapped_cap),
            failure_cap: number("failure_cap", 1, defaults.failure_cap),
            conflict_attempts: number("conflict_attempts", 1, defaults.conflict_attempts),
            gate_attempts: number("gate_attempts", 1, defaults.gate_attempts),
            land_attempts: number("land_attempts", 1, defaults.land_attempts),
            rescues: number("rescues", 0, defaults.rescues),
            transient_cap: number("transient_cap", 0, defaults.transient_cap),
            backoff_minutes,
            stalled_minutes: number("stalled_minutes", 1, defaults.stalled_minutes),
            max_handoffs: number("max_handoffs", 1, defaults.max_handoffs),
        }
    }

    /// Best effort: `<root>/.nucleos/workflow/speed.yaml`, else the defaults.
    pub fn load(project_root: &str) -> Self {
        std::fs::read_to_string(Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
            .map_or_else(|_| Self::default(), |text| Self::from_yaml(&text))
    }

    /// The retries of `kind` before its diagnose rung, counted after the first failure.
    pub fn retry_cap(&self, kind: Kind) -> i64 {
        let retries_of = |attempts: i64| attempts.saturating_sub(1).max(0);
        match kind {
            Kind::Wrapped => self.wrapped_cap,
            Kind::Died => self.died_cap,
            Kind::Fix | Kind::FinalFix => self.fix_cap,
            Kind::WatchdogFailure => retries_of(self.failure_cap),
            Kind::Conflict => retries_of(self.conflict_attempts),
            Kind::Gate => retries_of(self.gate_attempts),
            Kind::Land => retries_of(self.land_attempts),
            Kind::Merge | Kind::Stalled => UNKEYED_RETRIES,
            Kind::Rescue => 0,
            Kind::GateLoadWait => i64::MAX,
        }
    }

    /// The wait before the retry that follows `retries` earlier ones.
    pub fn backoff(&self, kind: Kind, retries: i64) -> Duration {
        wait(kind, retries, &self.backoff_minutes)
    }

    /// The next rung for `kind` given what it has `spent`.
    pub fn next_step(&self, kind: Kind, spent: Spent) -> Step {
        rung(
            kind,
            spent,
            self.retry_cap(kind),
            self.backoff(kind, spent.retries),
        )
    }
}

/// [`AutonomyLimits::retry_cap`] of the defaults, as a const for the const callers. A test keeps
/// the two equal.
pub(super) const fn retry_cap(kind: Kind) -> i64 {
    match kind {
        Kind::Wrapped
        | Kind::Died
        | Kind::Fix
        | Kind::FinalFix
        | Kind::Gate
        | Kind::Land
        | Kind::Merge
        | Kind::Stalled => 4,
        // FAILURE_CAP 4 and CONFLICT_ATTEMPTS 4 count attempts.
        Kind::WatchdogFailure | Kind::Conflict => 3,
        // The diagnose run is the rung after the retries: it has none of its own.
        Kind::Rescue => 0,
        // Bounded by time, see `LOAD_CAP_SECS`.
        Kind::GateLoadWait => i64::MAX,
    }
}

/// The first wait doubled per earlier retry, never more than `longest` (seconds).
fn doubling(first: u64, longest: u64, retries: i64) -> Duration {
    let doubled = first.saturating_mul(1_u64 << retries.clamp(0, 20));
    Duration::from_secs(doubled.min(longest))
}

fn wait(kind: Kind, retries: i64, schedule_minutes: &[u64]) -> Duration {
    match kind {
        // A handoff is progress, not a failure; a fix reacts to new evidence; the landing queue
        // and the resolver pace themselves; a stalled tree is detected once per quiet window
        // already. None of them waits.
        Kind::Wrapped
        | Kind::Fix
        | Kind::FinalFix
        | Kind::Conflict
        | Kind::Land
        | Kind::Rescue
        | Kind::Stalled => Duration::ZERO,
        Kind::Died | Kind::Gate | Kind::Merge => {
            let last = schedule_minutes.len().saturating_sub(1);
            let index = usize::try_from(retries.max(0))
                .unwrap_or(usize::MAX)
                .min(last);
            let minutes = schedule_minutes.get(index).copied().unwrap_or(0);
            Duration::from_secs(minutes.saturating_mul(60))
        }
        // Its own module pins a minute doubling to half an hour (`watchdog` tests); it moves to
        // the schedule with the branch that owns it.
        Kind::WatchdogFailure => doubling(60, 30 * 60, retries),
        Kind::GateLoadWait => doubling(30, 10 * 60, retries),
    }
}

fn rung(kind: Kind, spent: Spent, cap: i64, after: Duration) -> Step {
    let retry = match kind {
        Kind::GateLoadWait => {
            let next = spent
                .waited_secs
                .saturating_add(i64::try_from(after.as_secs()).unwrap_or(i64::MAX));
            next <= LOAD_CAP_SECS
        }
        _ => spent.retries < cap,
    };
    if retry {
        Step::Retry { after }
    } else if spent.diagnosed {
        Step::Park
    } else {
        Step::Diagnose
    }
}

/// [`AutonomyLimits::backoff`] of the defaults: the failure kinds wait 1, 5, 15, 30, then 60
/// minutes; the kinds that react to new evidence do not wait.
pub(super) fn backoff(kind: Kind, retries: i64) -> Duration {
    wait(kind, retries, &DEFAULT_BACKOFF_MINUTES)
}

/// The wait before retry number `retries` (0-based) of a post-merge gate that measured nothing:
/// the schedule of [`Kind::Gate`], so the postgate does not keep a copy of the numbers.
pub(crate) fn postgate_backoff(retries: i64) -> Duration {
    backoff(Kind::Gate, retries)
}

/// How many distinct rungs the default schedule has before its last value repeats.
pub(crate) const POSTGATE_RUNGS: i64 = DEFAULT_BACKOFF_MINUTES.len() as i64;

/// [`AutonomyLimits::next_step`] of the defaults.
pub(super) fn next_step(kind: Kind, spent: Spent) -> Step {
    rung(kind, spent, retry_cap(kind), backoff(kind, spent.retries))
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Stamps fix `k` of `cap` on branch `name`. Stamping the same `k` again (a replayed launch) keeps
/// the first time.
pub(super) fn stamp_fix(job: &mut TreeJob, name: &str, k: i64, cap: i64) {
    let Some(branch) = job.manifest.branches.get_mut(name) else {
        return;
    };
    branch.fix_cap = Some(cap);
    // `k` starts over after an owner answer, so only the latest entry can be a replay.
    if branch.fix_attempts.last().is_some_and(|last| last.k == k) {
        return;
    }
    branch.fix_attempts.push(FixAttempt { at: now(), k, cap });
}

/// Stamps the rescue run started after `dead_run` on the branch whose node is `node_id`. The root
/// and a node no branch owns have nowhere to keep it: `false`.
pub(super) fn stamp_rescue(job: &mut TreeJob, node_id: &str, dead_run: &str) -> bool {
    let Some(branch) = job
        .manifest
        .branches
        .values_mut()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
    else {
        return false;
    };
    if branch
        .rescue
        .as_ref()
        .is_none_or(|rescue| rescue.after_run != dead_run)
    {
        branch.rescue = Some(Rescue {
            at: now(),
            after_run: dead_run.to_owned(),
        });
    }
    true
}

/// [`stamp_rescue`] for a caller outside the job's lock. A failure is logged, not returned: the
/// rescue has already started, and the launch ledger still has it.
pub(super) async fn record_rescue(state: &AppState, node_id: &str, dead_run: &str) {
    if let Err(error) = try_record_rescue(state, node_id, dead_run).await {
        tracing::warn!(node = node_id, %error, "could not record the rescue run on its branch");
    }
}

async fn try_record_rescue(state: &AppState, node_id: &str, dead_run: &str) -> Result<(), String> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT t.id FROM tree_jobs t JOIN work_nodes n ON n.root_id = t.root_node_id \
         WHERE n.id = ?",
    )
    .bind(node_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some(job_id) = found else {
        return Ok(());
    };
    let lock = job_lock(&job_id);
    let _held = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, &job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if !stamp_rescue(&mut job, node_id, dead_run) {
        return Ok(());
    }
    job.updated_at = now();
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::{Branch, Manifest};

    fn job() -> TreeJob {
        let mut manifest = Manifest::new("j", "feat/tree", "Ship it", "C:/nowhere", &[]);
        let mut branch = Branch::new("api", &[], "rust", None);
        branch.node_id = Some("n-api".to_owned());
        manifest.branches.insert("api".to_owned(), branch);
        TreeJob {
            id: "j".to_owned(),
            root_node_id: "n-root".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "Ship it".to_owned(),
            state: "running".to_owned(),
            manifest,
            contract: None,
            created_at: now(),
            updated_at: now(),
        }
    }

    #[test]
    fn a_fix_is_stamped_once_per_k_and_a_fresh_count_appends() {
        let mut job = job();
        stamp_fix(&mut job, "api", 1, 4);
        stamp_fix(&mut job, "api", 1, 4);
        stamp_fix(&mut job, "api", 2, 4);
        // The owner answered: the count starts over.
        stamp_fix(&mut job, "api", 1, 2);
        stamp_fix(&mut job, "gone", 1, 2);
        let branch = &job.manifest.branches["api"];
        let kept: Vec<(i64, i64)> = branch.fix_attempts.iter().map(|a| (a.k, a.cap)).collect();
        assert_eq!(kept, [(1, 4), (2, 4), (1, 2)]);
        assert_eq!(branch.fix_cap, Some(2));
    }

    #[test]
    fn a_rescue_is_stamped_on_the_nodes_branch_only() {
        let mut job = job();
        assert!(!stamp_rescue(&mut job, "n-root", "r0"));
        assert!(stamp_rescue(&mut job, "n-api", "r1"));
        let first = job.manifest.branches["api"].rescue.clone().unwrap();
        assert_eq!(first.after_run, "r1");
        assert!(stamp_rescue(&mut job, "n-api", "r1"));
        assert_eq!(job.manifest.branches["api"].rescue, Some(first));
    }

    const ALL: [Kind; 12] = [
        Kind::Wrapped,
        Kind::Died,
        Kind::WatchdogFailure,
        Kind::Fix,
        Kind::FinalFix,
        Kind::Conflict,
        Kind::Rescue,
        Kind::Gate,
        Kind::Land,
        Kind::GateLoadWait,
        Kind::Merge,
        Kind::Stalled,
    ];

    fn spent(retries: i64) -> Spent {
        Spent {
            retries,
            ..Spent::default()
        }
    }

    #[test]
    fn every_count_kind_retries_three_or_four_times_before_the_diagnose_rung() {
        for kind in [
            Kind::Wrapped,
            Kind::Died,
            Kind::WatchdogFailure,
            Kind::Fix,
            Kind::FinalFix,
            Kind::Conflict,
            Kind::Gate,
            Kind::Land,
            Kind::Merge,
            Kind::Stalled,
        ] {
            let cap = retry_cap(kind);
            assert!((3..=4).contains(&cap), "{kind:?}: {cap}");
            for retries in 0..cap {
                assert!(
                    matches!(next_step(kind, spent(retries)), Step::Retry { .. }),
                    "{kind:?} retry {retries}"
                );
            }
            assert_eq!(next_step(kind, spent(cap)), Step::Diagnose, "{kind:?}");
        }
    }

    #[test]
    fn the_caps_per_kind_are_the_documented_numbers() {
        // Spec "Decidido": WRAPPED 4, DIED 4, FIX_CAP 4 (retries); FAILURE_CAP 4,
        // CONFLICT_ATTEMPTS 4, GATE_ATTEMPTS 5, LAND_ATTEMPTS 5 (attempts).
        assert_eq!(retry_cap(Kind::Wrapped), 4);
        assert_eq!(retry_cap(Kind::Died), 4);
        assert_eq!(retry_cap(Kind::WatchdogFailure) + 1, 4);
        assert_eq!(retry_cap(Kind::Fix), 4);
        assert_eq!(retry_cap(Kind::FinalFix), retry_cap(Kind::Fix));
        assert_eq!(retry_cap(Kind::Conflict) + 1, 4);
        assert_eq!(retry_cap(Kind::Gate) + 1, 5);
        assert_eq!(retry_cap(Kind::Land) + 1, 5);
        assert_eq!(retry_cap(Kind::Rescue), 0);
    }

    #[test]
    fn the_const_caps_are_the_runtime_defaults() {
        let limits = AutonomyLimits::default();
        for kind in ALL {
            assert_eq!(limits.retry_cap(kind), retry_cap(kind), "{kind:?}");
            for retries in [-3, 0, 1, 2, 3, 4, 5, 9, i64::MAX] {
                assert_eq!(
                    limits.backoff(kind, retries),
                    backoff(kind, retries),
                    "{kind:?}"
                );
                for diagnosed in [false, true] {
                    let spent = Spent {
                        retries,
                        waited_secs: 0,
                        diagnosed,
                    };
                    assert_eq!(limits.next_step(kind, spent), next_step(kind, spent));
                }
            }
        }
        assert_eq!(limits.rescues, 2);
        assert_eq!(limits.transient_cap, 16);
    }

    const SPEC_DEFAULTS: &str = "\
autonomy:
  auto_default: true
  fix_cap: 4
  died_cap: 4
  wrapped_cap: 4
  failure_cap: 4
  conflict_attempts: 4
  gate_attempts: 5
  land_attempts: 5
  rescues: 2
  transient_cap: 16
  backoff_minutes: [1, 5, 15, 30, 60]
";

    #[test]
    fn the_spec_values_written_out_read_as_the_defaults() {
        assert_eq!(
            AutonomyLimits::from_yaml(SPEC_DEFAULTS),
            AutonomyLimits::default()
        );
    }

    #[test]
    fn the_shipped_speed_yaml_carries_the_spec_defaults() {
        let shipped = include_str!("../../assets/nucleos-dev/.nucleos/workflow/speed.yaml");
        assert_eq!(
            AutonomyLimits::from_yaml(shipped),
            AutonomyLimits::default()
        );
        assert!(shipped.contains("fix_cap:"), "the keys are written out");
        assert!(shipped.contains("stalled_minutes: 30"));
        assert!(shipped.contains("max_handoffs: 3"));
    }

    #[test]
    fn the_stall_and_handoff_keys_are_read_and_floored() {
        let limits =
            AutonomyLimits::from_yaml("autonomy:\n  stalled_minutes: 10\n  max_handoffs: 5\n");
        assert_eq!((limits.stalled_minutes, limits.max_handoffs), (10, 5));
        let floored =
            AutonomyLimits::from_yaml("autonomy:\n  stalled_minutes: 0\n  max_handoffs: x\n");
        assert_eq!((floored.stalled_minutes, floored.max_handoffs), (30, 3));
    }

    /// The repo's own `speed.yaml` and the shipped asset copy carry the same `autonomy:` section,
    /// and both read back as the defaults (limits and default-answer knobs alike). The repo copy is
    /// local and untracked, so its assertions are skipped when it is absent.
    #[test]
    fn both_speed_yaml_copies_agree_on_the_autonomy_section() {
        let shipped = include_str!("../../assets/nucleos-dev/.nucleos/workflow/speed.yaml");
        let repo_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.nucleos/workflow/speed.yaml");
        let section = |text: &str| {
            let doc: serde_yaml::Value = serde_yaml::from_str(text).expect("speed.yaml parses");
            doc.get("autonomy").cloned()
        };
        assert!(
            section(shipped).is_some(),
            "shipped copy has an autonomy: section"
        );
        // `.nucleos/` is local and untracked, so a clean checkout such as CI has no repo copy.
        let Ok(repo) = std::fs::read_to_string(&repo_path) else {
            return;
        };
        // The repo's copy may omit the section (an absent section reads back as the defaults,
        // asserted below), but when present it must be the same as the shipped one.
        if let Some(repo_section) = section(&repo) {
            assert_eq!(Some(repo_section), section(shipped));
        }
        assert_eq!(AutonomyLimits::from_yaml(&repo), AutonomyLimits::default());
        assert_eq!(
            super::super::auto_default::Config::from_yaml(&repo),
            super::super::auto_default::Config::default()
        );
    }

    /// Spec "Migração": the old values in `speed.yaml` give back the old limits.
    #[test]
    fn the_old_values_restore_the_old_limits() {
        let old = AutonomyLimits::from_yaml(
            "autonomy:\n  fix_cap: 2\n  died_cap: 2\n  wrapped_cap: 3\n  failure_cap: 2\n  \
             conflict_attempts: 2\n  gate_attempts: 3\n  land_attempts: 3\n  rescues: 1\n",
        );
        assert_eq!(old.retry_cap(Kind::Fix), 2);
        assert_eq!(old.retry_cap(Kind::FinalFix), 2);
        assert_eq!(old.retry_cap(Kind::Died), 2);
        assert_eq!(old.retry_cap(Kind::Wrapped), 3);
        // Attempts: the park came at the second failure / request / at the third gate / landing.
        assert_eq!(old.retry_cap(Kind::WatchdogFailure), 1);
        assert_eq!(old.retry_cap(Kind::Conflict), 1);
        assert_eq!(old.retry_cap(Kind::Gate), 2);
        assert_eq!(old.retry_cap(Kind::Land), 2);
        assert_eq!(old.rescues, 1);
        assert_eq!(next_step_of(&old, Kind::Died, 1), Some(true));
        assert_eq!(next_step_of(&old, Kind::Died, 2), Some(false));
        assert_eq!(next_step_of(&old, Kind::Conflict, 1), Some(false));
    }

    /// `Some(true)` when the rung is a retry, `Some(false)` at the diagnose rung.
    fn next_step_of(limits: &AutonomyLimits, kind: Kind, retries: i64) -> Option<bool> {
        match limits.next_step(kind, spent(retries)) {
            Step::Retry { .. } => Some(true),
            Step::Diagnose => Some(false),
            Step::Park => None,
        }
    }

    #[test]
    fn a_missing_file_section_or_key_and_a_mistyped_value_keep_the_defaults() {
        let defaults = AutonomyLimits::default();
        assert_eq!(AutonomyLimits::load("C:/no/such/project"), defaults);
        assert_eq!(AutonomyLimits::from_yaml("{{ not yaml"), defaults);
        assert_eq!(
            AutonomyLimits::from_yaml("nodes:\n  max_depth: 3\n"),
            defaults
        );
        assert_eq!(
            AutonomyLimits::from_yaml("autonomy:\n  auto_default: true\n"),
            defaults
        );
        let mistyped = AutonomyLimits::from_yaml(
            "autonomy:\n  fix_cap: many\n  died_cap: -1\n  gate_attempts: 0\n  rescues: 1.5\n  \
             backoff_minutes: [1, soon]\n",
        );
        assert_eq!(mistyped, defaults);
        assert_eq!(
            AutonomyLimits::from_yaml("autonomy:\n  backoff_minutes: []\n"),
            defaults
        );
        // One good key among bad ones is still read.
        let one = AutonomyLimits::from_yaml("autonomy:\n  died_cap: 7\n  fix_cap: x\n");
        assert_eq!(one.died_cap, 7);
        assert_eq!(one.fix_cap, defaults.fix_cap);
    }

    #[test]
    fn a_project_file_is_read_from_its_workflow_dir() {
        let root = std::env::temp_dir().join(format!("ladder-limits-{}", std::process::id()));
        let workflow = root.join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "autonomy:\n  wrapped_cap: 9\n  backoff_minutes: [2, 3]\n",
        )
        .unwrap();

        let limits = AutonomyLimits::load(root.to_str().unwrap());

        assert_eq!(limits.retry_cap(Kind::Wrapped), 9);
        let minutes = |n| limits.backoff(Kind::Died, n).as_secs() / 60;
        assert_eq!((0..4).map(minutes).collect::<Vec<_>>(), [2, 3, 3, 3]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_spent_diagnose_run_leaves_only_the_park() {
        for kind in ALL {
            let spent = Spent {
                retries: retry_cap(kind).min(1000),
                waited_secs: LOAD_CAP_SECS,
                diagnosed: true,
            };
            assert_eq!(next_step(kind, spent), Step::Park, "{kind:?}");
        }
    }

    #[test]
    fn the_diagnose_run_has_no_retries_of_its_own() {
        assert_eq!(next_step(Kind::Rescue, spent(0)), Step::Diagnose);
        let spent = Spent {
            diagnosed: true,
            ..Spent::default()
        };
        assert_eq!(next_step(Kind::Rescue, spent), Step::Park);
    }

    #[test]
    fn a_retry_never_comes_back_after_the_diagnose_rung_even_with_a_stale_count() {
        // Counts only grow between answers; a larger count than the cap is still past the cap.
        assert_eq!(next_step(Kind::Fix, spent(40)), Step::Diagnose);
        assert_eq!(
            next_step(
                Kind::Fix,
                Spent {
                    retries: 40,
                    diagnosed: true,
                    ..Spent::default()
                }
            ),
            Step::Park
        );
    }

    #[test]
    fn backoff_of_a_failure_is_one_five_fifteen_thirty_then_sixty_minutes() {
        let minutes = |kind, retries| backoff(kind, retries).as_secs() / 60;
        for kind in [Kind::Died, Kind::Gate, Kind::Merge] {
            assert_eq!(
                (0..7).map(|n| minutes(kind, n)).collect::<Vec<_>>(),
                [1, 5, 15, 30, 60, 60, 60],
                "{kind:?}"
            );
        }
        // Still on its own doubling until the watchdog's branch switches it (module doc).
        assert_eq!(
            (0..7)
                .map(|n| backoff(Kind::WatchdogFailure, n).as_secs())
                .collect::<Vec<_>>(),
            [60, 120, 240, 480, 960, 1800, 1800]
        );
    }

    #[test]
    fn kinds_that_react_to_new_evidence_do_not_wait() {
        for kind in [
            Kind::Wrapped,
            Kind::Fix,
            Kind::FinalFix,
            Kind::Conflict,
            Kind::Land,
            Kind::Rescue,
            Kind::Stalled,
        ] {
            for retries in 0..8 {
                assert_eq!(backoff(kind, retries), Duration::ZERO, "{kind:?}");
            }
        }
        assert_eq!(
            next_step(Kind::Fix, spent(0)),
            Step::Retry {
                after: Duration::ZERO
            }
        );
    }

    #[test]
    fn backoff_survives_absurd_counts() {
        for kind in ALL {
            let _ = backoff(kind, i64::MAX);
            let _ = backoff(kind, -3);
        }
        assert_eq!(backoff(Kind::Died, i64::MAX), Duration::from_secs(3600));
        assert_eq!(backoff(Kind::Died, -3), Duration::from_secs(60));
        let huge = AutonomyLimits {
            backoff_minutes: vec![u64::MAX],
            ..AutonomyLimits::default()
        };
        assert_eq!(huge.backoff(Kind::Gate, 2), Duration::from_secs(u64::MAX));
    }

    #[test]
    fn a_starved_gate_waits_30s_doubling_to_10_minutes() {
        let secs = |waits| backoff(Kind::GateLoadWait, waits).as_secs();
        assert_eq!(
            (0..7).map(secs).collect::<Vec<_>>(),
            [30, 60, 120, 240, 480, 600, 600]
        );
    }

    #[test]
    fn a_starved_gate_leaves_the_retry_rung_only_when_the_wait_would_pass_six_hours() {
        let waiting = |waits, waited_secs| {
            next_step(
                Kind::GateLoadWait,
                Spent {
                    retries: waits,
                    waited_secs,
                    diagnosed: false,
                },
            )
        };
        assert_eq!(
            waiting(0, 0),
            Step::Retry {
                after: Duration::from_secs(30)
            }
        );
        // Ten minutes still fit exactly; one second more does not.
        assert_eq!(
            waiting(9, LOAD_CAP_SECS - 600),
            Step::Retry {
                after: Duration::from_secs(600)
            }
        );
        assert_eq!(waiting(9, LOAD_CAP_SECS - 599), Step::Diagnose);
        assert_eq!(waiting(9, LOAD_CAP_SECS), Step::Diagnose);
    }

    #[test]
    fn the_waits_of_a_starved_gate_add_up_to_just_under_six_hours() {
        let mut waited = 0;
        let mut waits = 0;
        while let Step::Retry { after } = next_step(
            Kind::GateLoadWait,
            Spent {
                retries: waits,
                waited_secs: waited,
                diagnosed: false,
            },
        ) {
            waited += after.as_secs() as i64;
            waits += 1;
        }
        assert!(waited <= LOAD_CAP_SECS);
        assert!(waited > LOAD_CAP_SECS - 600, "{waited}");
    }
}
