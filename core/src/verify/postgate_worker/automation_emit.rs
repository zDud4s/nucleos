//! The `local_green` event of the project automations.
//!
//! Without a release branch, the green sha of the integration branch is what a `push` rule on
//! `published_green` answers; with one, the `Promote` executor emits `promoted` instead. No state of
//! its own: a firing is recorded once per rule and sha (`automations::firings`), so emitting the same
//! green on every tick queues one push.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::automations::{self, Event, preconditions};
use crate::config::AutopilotRules;
use crate::execution::git_exec;
use crate::verify::postgate::{State, covers_local_targets};

/// Why `local_green` was not emitted on this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SkipReason {
    /// A release branch is set: the `Promote` executor emits `promoted` instead. The normal path.
    ReleaseBranchSet,
    /// Autopilot has no `gate_targets`: no green can ever say it covered the local targets.
    NoGateTargets,
    /// The last green did not record which targets it covered.
    GreenTargetsMissing,
    /// The last green did not cover every local target.
    GreenNotCovering,
    /// The gate state has no green sha that can be promoted (red, not yet green, or unreachable).
    NoPromotableGreen,
}

impl SkipReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReleaseBranchSet => "release_branch_set",
            Self::NoGateTargets => "no_gate_targets",
            Self::GreenTargetsMissing => "green_targets_missing",
            Self::GreenNotCovering => "green_not_covering_local_targets",
            Self::NoPromotableGreen => "no_promotable_green",
        }
    }
}

/// Names which synchronous precondition of `local_green` failed, in the order they are checked.
/// Mirrors `release_branch().is_none() && covers_local_targets(state, rules)`.
fn local_green_precondition(
    release_branch_set: bool,
    gate_targets_set: bool,
    green_targets: Option<&[String]>,
    local_targets: &[String],
) -> Result<(), SkipReason> {
    if release_branch_set {
        return Err(SkipReason::ReleaseBranchSet);
    }
    if !gate_targets_set {
        return Err(SkipReason::NoGateTargets);
    }
    let Some(covered) = green_targets else {
        return Err(SkipReason::GreenTargetsMissing);
    };
    if !local_targets.iter().all(|target| covered.contains(target)) {
        return Err(SkipReason::GreenNotCovering);
    }
    Ok(())
}

/// At most one skip line per `(project_id, reason)` per this interval.
const SKIP_LOG_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// When each `(project_id, reason)` skip was last logged.
static SKIP_LOGGED: LazyLock<Mutex<HashMap<(String, SkipReason), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether a line is due: never logged, or logged at least `interval` ago.
fn should_log(last: Option<Instant>, now: Instant, interval: Duration) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= interval)
}

/// Logs why `local_green` was skipped, rate-limited per project and reason.
fn log_skip(project_id: &str, reason: SkipReason) {
    let now = Instant::now();
    {
        let Ok(mut logged) = SKIP_LOGGED.lock() else {
            return;
        };
        let key = (project_id.to_owned(), reason);
        if !should_log(logged.get(&key).copied(), now, SKIP_LOG_INTERVAL) {
            return;
        }
        logged.insert(key, now);
    }
    match reason {
        SkipReason::ReleaseBranchSet => tracing::info!(
            project_id,
            reason = reason.as_str(),
            "local_green not emitted here: the promote emits `promoted`"
        ),
        SkipReason::NoPromotableGreen => tracing::info!(
            project_id,
            reason = reason.as_str(),
            "local_green not emitted: no promotable green sha"
        ),
        _ => tracing::warn!(
            project_id,
            reason = reason.as_str(),
            "local_green not emitted: push-when-green automations cannot fire"
        ),
    }
}

/// Emits `local_green` for the gate's green sha when there is one and no release branch.
pub(super) async fn emit_local_green_if_due(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    project_root: &Path,
    state: &State,
    rules: &AutopilotRules,
) {
    // The settings-only condition is the one the HTTP door refuses automations on.
    let targets_declared = preconditions::gate_targets_declared(rules);
    if rules.release_branch().is_some() || !targets_declared || !covers_local_targets(state, rules)
    {
        // The guard above decides; the pure function only names which precondition failed.
        let reason = local_green_precondition(
            rules.release_branch().is_some(),
            targets_declared,
            state.green_targets.as_deref(),
            &rules.local_targets(),
        )
        .err()
        .unwrap_or(SkipReason::GreenNotCovering);
        log_skip(project_id, reason);
        return;
    }
    let deadline = std::time::Instant::now() + git_exec::OPERATION_TIMEOUT;
    let Some(sha) = state.promotable_green(project_root, deadline).await else {
        log_skip(project_id, SkipReason::NoPromotableGreen);
        return;
    };
    automations::dispatch(
        pool,
        project_id,
        Event::LocalGreen {
            sha,
            branch: state.target.clone(),
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Fixture, GATE_ON, RELEASE_ON, fixture};
    use super::*;
    use crate::project::rules::testing::publish_automations;
    use crate::verify::postgate as verify_postgate;

    fn targets(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn precondition_names_the_release_branch_first() {
        assert_eq!(
            local_green_precondition(true, false, None, &[]),
            Err(SkipReason::ReleaseBranchSet)
        );
    }

    #[test]
    fn precondition_names_missing_gate_targets() {
        let covered = targets(&["core"]);
        assert_eq!(
            local_green_precondition(false, false, Some(&covered), &[]),
            Err(SkipReason::NoGateTargets)
        );
    }

    #[test]
    fn precondition_names_a_green_without_recorded_targets() {
        assert_eq!(
            local_green_precondition(false, true, None, &targets(&["core"])),
            Err(SkipReason::GreenTargetsMissing)
        );
    }

    #[test]
    fn precondition_names_a_green_that_misses_a_local_target() {
        let covered = targets(&["core"]);
        assert_eq!(
            local_green_precondition(false, true, Some(&covered), &targets(&["core", "hooks"])),
            Err(SkipReason::GreenNotCovering)
        );
    }

    #[test]
    fn precondition_passes_when_every_local_target_is_covered() {
        let covered = targets(&["core", "hooks"]);
        assert_eq!(
            local_green_precondition(false, true, Some(&covered), &targets(&["core"])),
            Ok(())
        );
    }

    #[test]
    fn should_log_when_never_logged() {
        assert!(should_log(None, Instant::now(), SKIP_LOG_INTERVAL));
    }

    #[test]
    fn should_not_log_again_within_the_interval() {
        let last = Instant::now();
        let now = last + Duration::from_secs(59 * 60);
        assert!(!should_log(Some(last), now, SKIP_LOG_INTERVAL));
    }

    #[test]
    fn should_log_again_once_the_interval_has_passed() {
        let last = Instant::now();
        assert!(should_log(
            Some(last),
            last + SKIP_LOG_INTERVAL,
            SKIP_LOG_INTERVAL
        ));
    }

    #[test]
    fn should_not_log_when_the_clock_is_behind_the_last_line() {
        let now = Instant::now();
        assert!(!should_log(
            Some(now + Duration::from_secs(1)),
            now,
            SKIP_LOG_INTERVAL
        ));
    }

    const RULE_ON: &str = "rules:\n  - name: push-when-green\n    enabled: true\n    on: {event: published_green}\n    do: {action: push, remote: origin}\n";
    const RULE_OFF: &str = "rules:\n  - name: push-when-green\n    enabled: false\n    on: {event: published_green}\n    do: {action: push, remote: origin}\n";

    /// `GATE_ON` plus the owner's placement of the gate targets: `core` runs locally.
    fn gate_on_with_targets() -> String {
        format!("{GATE_ON}gate_targets:\n  core: local\n")
    }

    /// Marks `main`'s tip green and returns it, recording that the green covered `core`.
    async fn main_is_green(f: &Fixture) -> String {
        let sha = main_is_green_without_targets(f).await;
        sqlx::query(
            "UPDATE postgate_state SET green_targets = '[\"core\"]' WHERE project_id = 'alpha'",
        )
        .execute(&f.pool)
        .await
        .unwrap();
        sha
    }

    /// Marks `main`'s tip green without recording which targets the green covered.
    async fn main_is_green_without_targets(f: &Fixture) -> String {
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &f.tip)
            .await
            .unwrap();
        f.tip.clone()
    }

    async fn emit(f: &Fixture) {
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .expect("a gate state");
        let rules = crate::project::rules::autopilot("alpha").expect("the stored rules");
        emit_local_green_if_due(&f.pool, "alpha", &f.root, &state, &rules).await;
    }

    /// `(sha, branch)` of every queued `push-sha`.
    async fn pushes(f: &Fixture) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT json_extract(args, '$.sha'), json_extract(args, '$.branch') FROM vcs_requests
             WHERE op = 'push-sha' ORDER BY id",
        )
        .fetch_all(&f.pool)
        .await
        .unwrap()
    }

    async fn firings(f: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM automation_firings")
            .fetch_one(&f.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_green_sha_with_the_rule_on_queues_one_push_sha() {
        let f = fixture(Some(&gate_on_with_targets())).await;
        publish_automations("alpha", RULE_ON);
        let green = main_is_green(&f).await;

        emit(&f).await;

        assert_eq!(pushes(&f).await, vec![(green, "main".to_owned())]);
    }

    #[tokio::test]
    async fn emitting_the_same_green_on_every_tick_queues_one_push_only() {
        let f = fixture(Some(&gate_on_with_targets())).await;
        publish_automations("alpha", RULE_ON);
        main_is_green(&f).await;

        for _ in 0..3 {
            emit(&f).await;
        }

        assert_eq!(firings(&f).await, 1);
        assert_eq!(pushes(&f).await.len(), 1);
    }

    #[tokio::test]
    async fn with_a_release_branch_set_nothing_is_emitted_here() {
        let f = fixture(Some(RELEASE_ON)).await;
        publish_automations("alpha", RULE_ON);
        main_is_green(&f).await;

        emit(&f).await;

        assert_eq!(firings(&f).await, 0, "the promote is the emitter");
        assert!(pushes(&f).await.is_empty());
    }

    #[tokio::test]
    async fn with_the_rule_off_nothing_is_queued_even_on_green() {
        let f = fixture(Some(&gate_on_with_targets())).await;
        publish_automations("alpha", RULE_OFF);
        main_is_green(&f).await;

        emit(&f).await;

        assert_eq!(firings(&f).await, 0);
        assert!(pushes(&f).await.is_empty());
    }

    #[tokio::test]
    async fn a_push_rule_emits_nothing_while_gate_targets_is_absent() {
        let f = fixture(Some(GATE_ON)).await;
        publish_automations("alpha", RULE_ON);
        main_is_green(&f).await;

        emit(&f).await;

        assert_eq!(firings(&f).await, 0);
        assert!(pushes(&f).await.is_empty());
    }

    #[tokio::test]
    async fn without_gate_targets_no_local_green_is_emitted() {
        let f = fixture(Some(GATE_ON)).await;
        publish_automations("alpha", RULE_ON);
        main_is_green_without_targets(&f).await;

        emit(&f).await;

        assert_eq!(firings(&f).await, 0);
        assert!(pushes(&f).await.is_empty());
    }

    #[tokio::test]
    async fn no_local_green_when_a_local_target_is_not_covered() {
        let f = fixture(Some(&format!(
            "{GATE_ON}gate_targets:\n  core: local\n  hooks: local\n"
        )))
        .await;
        publish_automations("alpha", RULE_ON);
        main_is_green(&f).await; // covers only core

        emit(&f).await;

        assert_eq!(firings(&f).await, 0);
        assert!(pushes(&f).await.is_empty());
    }

    #[tokio::test]
    async fn a_red_or_not_yet_green_state_emits_nothing() {
        let f = fixture(Some(&gate_on_with_targets())).await;
        publish_automations("alpha", RULE_ON);
        main_is_green(&f).await;
        sqlx::query(
            "UPDATE postgate_state SET last_green_sha = NULL, covered_sha = NULL WHERE project_id = 'alpha'",
        )
        .execute(&f.pool)
        .await
        .unwrap();

        emit(&f).await;

        assert_eq!(firings(&f).await, 0);
        assert!(pushes(&f).await.is_empty());
    }
}
