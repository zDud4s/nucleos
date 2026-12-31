//! The pure half of `verify`: which units a request needs, and how the ticket reads back.
//!
//! Nothing here touches the disk, the database or a process. [`plan`] turns a map, the changed
//! paths and the caller's `kind`/`scope` into the list of units to run; [`assemble`] turns a
//! stored request plus the live state of its `verify_runs` rows into the ticket a caller sees.
//! Keeping both pure is what lets the whole decision table be tested without a daemon.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::test_select::{Reason, select};
use crate::tests_map::MapState;
use crate::verify::runs::{
    STATUS_ERRORED, STATUS_FAILED, STATUS_INFRA, STATUS_PASSED, STATUS_QUEUED, STATUS_RUNNING,
    STATUS_SKIPPED_CACHED, STATUS_SUPERSEDED, State,
};
use crate::verify::store::{PlannedUnit, RequestRow};

/// What a unit does: the group's cheap `check` command, or its `command` (the tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Check,
    Test,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Check => "check",
            Kind::Test => "test",
        }
    }
}

/// How wide the request reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopeArg {
    /// What the caller changed, selected through the map.
    Own,
    /// What the whole branch changed since its base, selected through the map.
    Scope,
    /// The project's `gate_command`, whatever changed.
    Full,
}

impl ScopeArg {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeArg::Own => "own",
            ScopeArg::Scope => "scope",
            ScopeArg::Full => "full",
        }
    }
}

pub const NO_MAP_OWN_NOTE: &str =
    "no selection: this project has no nucleos.tests.yaml; run your targeted tests";
pub const NOTHING_CHANGED_NOTE: &str = "nothing changed since the base; no group is selected";

/// Paths named in one `why`; a hundred-file change must not make a hundred-file sentence.
const WHY_PATHS: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub units: Vec<PlannedUnit>,
    pub unclaimed: Vec<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanError {
    InvalidMap(Vec<String>),
    NoGateCommand,
    BadGateCommand(String),
    FullRefused(String),
}

/// The unit that runs the project's `gate_command`. It never goes to the cache (`cacheable`
/// false): the command is opaque, so nothing says which files it reads.
fn gate_unit(gate_command: Option<&str>) -> Result<PlannedUnit, PlanError> {
    let command = gate_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .ok_or(PlanError::NoGateCommand)?;
    let argv = crate::gate::split_command(command).map_err(PlanError::BadGateCommand)?;
    if argv.is_empty() {
        return Err(PlanError::BadGateCommand(
            "the gate_command is empty".into(),
        ));
    }
    Ok(PlannedUnit {
        group: None,
        argv,
        why: "gate_command".into(),
        fingerprint: None,
        cacheable: false,
        run_id: None,
        cached_from: None,
        skipped: None,
    })
}

fn why(reason: &Reason) -> String {
    match reason {
        Reason::FullSweep { path } => format!("full sweep: {path}"),
        Reason::Unclaimed => "unclaimed paths".into(),
        Reason::Paths { paths } => {
            let shown = paths
                .iter()
                .take(WHY_PATHS)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            match paths.len().saturating_sub(WHY_PATHS) {
                0 => format!("paths: {shown}"),
                more => format!("paths: {shown} and {more} more"),
            }
        }
    }
}

/// The units a request needs.
///
/// `full_allowed` is false while the project gates after landing, where a full run is the gate's
/// job and not a session's. `filters` lets a group's `filters` narrow its `select`; it is for a
/// session's own iteration runs, a tree leaf's gate over its own diff (`submit_narrowed`) and the
/// intermediate job item and feature-branch merge gates (`verify::scope_gate`), never for the
/// postgate, a probe, a flake check, the integration gate, the land or an evidence run, which
/// measure the whole group. A filtered run of the `core` group goes through
/// `scripts/gates.sh core --filter`, so only its test step is narrowed; the crates it tests are
/// narrowed separately by `verify::gate_crates`, and neither green is cached or land evidence.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    map: &MapState,
    kind: Kind,
    scope: ScopeArg,
    changed: &[String],
    fillable: &BTreeSet<String>,
    gate_command: Option<&str>,
    full_allowed: bool,
    filters: bool,
) -> Result<Plan, PlanError> {
    if scope == ScopeArg::Full {
        if !full_allowed {
            return Err(PlanError::FullRefused(
                "scope full is refused while the project gates after landing".into(),
            ));
        }
        return Ok(Plan {
            units: vec![gate_unit(gate_command)?],
            unclaimed: Vec::new(),
            note: None,
        });
    }

    let map = match map {
        MapState::Invalid(errors) => return Err(PlanError::InvalidMap(errors.clone())),
        MapState::Absent => {
            // Without a map `own` has nothing to select from, but `scope` can still be answered
            // by the one command the project does declare.
            return if scope == ScopeArg::Own {
                Ok(Plan {
                    units: Vec::new(),
                    unclaimed: Vec::new(),
                    note: Some(NO_MAP_OWN_NOTE.into()),
                })
            } else {
                Ok(Plan {
                    units: vec![gate_unit(gate_command)?],
                    unclaimed: Vec::new(),
                    note: Some(
                        "no test map: the scope falls back to the project's gate_command".into(),
                    ),
                })
            };
        }
        MapState::Valid(map) => map,
    };

    if changed.is_empty() {
        return Ok(Plan {
            units: Vec::new(),
            unclaimed: Vec::new(),
            note: Some(NOTHING_CHANGED_NOTE.into()),
        });
    }

    let selection = select(map, changed, fillable, filters);
    let mut note = None;
    if selection.full {
        // Every unit carries the same reason when the selection is full, so the first names it.
        let cause = match selection.units.first().map(|unit| &unit.reason) {
            Some(Reason::FullSweep { path }) => format!("{path} is a full-sweep path"),
            _ => "paths no group claims".into(),
        };
        note = Some(format!("every group runs: {cause}"));
    }

    let units = selection
        .units
        .iter()
        .map(|unit| {
            let group = map.tests.groups.get(&unit.group);
            let (argv, cacheable, skipped) = match kind {
                Kind::Test => (
                    unit.argv.clone(),
                    group.is_none_or(|group| group.cache),
                    None,
                ),
                Kind::Check => match group.and_then(|group| group.check.as_deref()) {
                    Some(check) => (
                        crate::gate::split_command(check).unwrap_or_default(),
                        group.is_none_or(|group| group.cache),
                        None,
                    ),
                    None => (
                        Vec::new(),
                        false,
                        Some("this group has no `check` command".to_string()),
                    ),
                },
            };
            PlannedUnit {
                group: Some(unit.group.clone()),
                argv,
                why: why(&unit.reason),
                fingerprint: None,
                cacheable,
                run_id: None,
                cached_from: None,
                skipped,
            }
        })
        .collect();

    Ok(Plan {
        units,
        unclaimed: selection.unclaimed,
        note,
    })
}

/// The daemon's probe: the named groups run whole (their `command`, never `select`), uncached.
/// A name the map lacks is a skipped unit, not an error; no map means no group to prove.
pub fn plan_groups(map: &MapState, kind: Kind, names: &[String]) -> Result<Plan, PlanError> {
    let map = match map {
        MapState::Invalid(errors) => return Err(PlanError::InvalidMap(errors.clone())),
        MapState::Absent => {
            return Ok(Plan {
                units: Vec::new(),
                unclaimed: Vec::new(),
                note: Some("no test map at this commit; no group to prove".into()),
            });
        }
        MapState::Valid(map) => map,
    };
    let mut seen = BTreeSet::new();
    let units = names
        .iter()
        .filter(|name| seen.insert(name.as_str()))
        .map(|name| {
            let (argv, skipped) = match (map.tests.groups.get(name), kind) {
                (None, _) => (
                    Vec::new(),
                    Some(format!("group {name} is not in the map at this commit")),
                ),
                (Some(group), Kind::Test) => (
                    crate::gate::split_command(&group.command).unwrap_or_default(),
                    None,
                ),
                (Some(group), Kind::Check) => match group.check.as_deref() {
                    Some(check) => (crate::gate::split_command(check).unwrap_or_default(), None),
                    None => (
                        Vec::new(),
                        Some("this group has no `check` command".to_string()),
                    ),
                },
            };
            PlannedUnit {
                group: Some(name.clone()),
                argv,
                why: "named by the daemon's probe".into(),
                fingerprint: None,
                cacheable: false,
                run_id: None,
                cached_from: None,
                skipped,
            }
        })
        .collect();
    Ok(Plan {
        units,
        unclaimed: Vec::new(),
        note: Some("probe: the named groups run whole".into()),
    })
}

/// A fix's re-gate, first step: each `(group, test ids)` that failed before runs its
/// `select` narrowed to exactly those tests. A group the map lacks, or one that cannot be narrowed
/// to ids (`test_select::recheck_argv`), contributes no unit: the full scope gate that follows a
/// green recheck measures it anyway. No unit at all is an empty plan, which reads `nothing_ran`.
pub fn plan_recheck(map: &MapState, failed: &[(String, Vec<String>)]) -> Result<Plan, PlanError> {
    let map = match map {
        MapState::Invalid(errors) => return Err(PlanError::InvalidMap(errors.clone())),
        MapState::Absent => {
            return Ok(Plan {
                units: Vec::new(),
                unclaimed: Vec::new(),
                note: Some("no test map: nothing to recheck".into()),
            });
        }
        MapState::Valid(map) => map,
    };
    let units = failed
        .iter()
        .filter_map(|(name, ids)| {
            let argv = crate::test_select::recheck_argv(map.tests.groups.get(name)?, ids)?;
            Some(PlannedUnit {
                group: Some(name.clone()),
                argv,
                why: format!(
                    "recheck of the {} test(s) that failed before the fix",
                    ids.len()
                ),
                fingerprint: None,
                cacheable: false,
                run_id: None,
                cached_from: None,
                skipped: None,
            })
        })
        .collect();
    Ok(Plan {
        units,
        unclaimed: Vec::new(),
        note: Some("recheck: only the tests that failed in the previous gate".into()),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Progress {
    pub total: usize,
    pub finished: usize,
    pub queued: usize,
    pub running: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnitReport {
    pub group: Option<String>,
    pub argv: Vec<String>,
    pub why: String,
    /// queued|running|passed|failed|errored|skipped_cached|skipped|superseded|unknown
    pub status: String,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub output_tail: Option<String>,
    pub skipped_reason: Option<String>,
    pub run_id: Option<i64>,
    pub cached_from: Option<i64>,
    /// Set on a failed unit whose group is already red on the target branch; it does not change
    /// the unit's status or the ticket's verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already_failing: Option<String>,
    /// The test ids the runner printed for a failed unit; `None` when it printed none or the
    /// runner is not covered (`verify::failures`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_tests: Option<Vec<String>>,
    /// Best-effort repo-relative files those failures point at.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_files: Vec<String>,
    /// Set on a failed unit whose red already belongs to an incident (`verify::inherit`): "incident
    /// #N ... do not fix it".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited: Option<String>,
    /// Set while the unit classification waits on a master proof (`probe #N` / `reprobe #N`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<String>,
    /// Why a failed unit is the session own failure (for example "rebase to check ...").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_inherited: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ticket {
    pub ticket: i64,
    pub done: bool,
    /// Some exactly when `done`: "passed" | "failed" | "errored" | "superseded" | "nothing_ran".
    pub verdict: Option<String>,
    pub project_id: String,
    pub worktree: String,
    pub kind: String,
    pub scope: String,
    pub base: Option<String>,
    pub note: Option<String>,
    pub unclaimed: Vec<String>,
    pub progress: Progress,
    pub units: Vec<UnitReport>,
    /// The `task_claims.id` of the incidents this ticket red units were classified as inheriting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inherited_task_ids: Vec<i64>,
}

fn report(unit: &PlannedUnit, live: &HashMap<i64, State>) -> UnitReport {
    let mut report = UnitReport {
        group: unit.group.clone(),
        argv: unit.argv.clone(),
        why: unit.why.clone(),
        status: "unknown".into(),
        duration_ms: None,
        exit_code: None,
        output_tail: None,
        skipped_reason: None,
        run_id: unit.run_id,
        cached_from: unit.cached_from,
        already_failing: None,
        failed_tests: None,
        failed_files: Vec::new(),
        inherited: None,
        pending: None,
        not_inherited: None,
    };
    if let Some(reason) = &unit.skipped {
        report.status = "skipped".into();
        report.skipped_reason = Some(reason.clone());
    } else if let Some(cached) = unit.cached_from {
        report.status = STATUS_SKIPPED_CACHED.into();
        report.skipped_reason = Some(format!(
            "a green run #{cached} over the same fingerprint is reused"
        ));
    } else if let Some(state) = unit.run_id.and_then(|id| live.get(&id)) {
        report.status = state.status.clone();
        report.exit_code = state.exit_code;
        report.duration_ms = state.duration_ms;
        // Only a run that went wrong has a tail worth reading; a green one is noise.
        if state.status == STATUS_FAILED
            || state.status == STATUS_ERRORED
            || state.status == STATUS_INFRA
        {
            report.output_tail = state.output_tail.clone();
        }
        if state.status == STATUS_SUPERSEDED {
            report.skipped_reason = state.output_tail.clone();
        }
        if state.status == STATUS_FAILED
            && let Some(failures) = &state.failed_tests
        {
            report.failed_tests = Some(failures.tests.iter().cloned().collect());
            report.failed_files = failures.files.iter().cloned().collect();
        }
    }
    report
}

/// The ticket for `request`, given the live state of its `verify_runs` rows by id.
///
/// The request's state is derived here from its units and never stored, so it cannot disagree
/// with the rows it summarises.
pub fn assemble(request: &RequestRow, live: &HashMap<i64, State>) -> Ticket {
    let units: Vec<UnitReport> = request.plan.iter().map(|unit| report(unit, live)).collect();

    let total = units.len();
    let is_queued = |unit: &UnitReport| unit.status == STATUS_QUEUED;
    let is_running = |unit: &UnitReport| unit.status == STATUS_RUNNING;
    let queued = units.iter().filter(|unit| is_queued(unit)).count();
    let finished = units
        .iter()
        .filter(|unit| !is_queued(unit) && !is_running(unit))
        .count();
    let running = units
        .iter()
        .filter(|unit| is_running(unit))
        .map(|unit| unit.group.clone().unwrap_or_else(|| unit.argv.join(" ")))
        .collect();

    let done = finished == total;
    let verdict = done.then(|| {
        let any = |status: &str| units.iter().any(|unit| unit.status == status);
        if any(STATUS_FAILED) {
            "failed"
        } else if any(STATUS_ERRORED) || any(STATUS_INFRA) || any("unknown") {
            // An infra unit leaves the ticket `errored` (unmeasured, never a red); the unit's own
            // status and tail say it was the broker (`scope_gate::scope_outcome`).
            "errored"
        } else if any(STATUS_SUPERSEDED) {
            // A unit that never ran leaves the ticket unmeasured: never a pass, never a red.
            "superseded"
        } else if any(STATUS_PASSED) || any(STATUS_SKIPPED_CACHED) {
            "passed"
        } else {
            "nothing_ran"
        }
        .to_string()
    });

    Ticket {
        ticket: request.id,
        done,
        verdict,
        project_id: request.project_id.clone(),
        worktree: request.worktree.clone(),
        kind: request.kind.clone(),
        scope: request.scope.clone(),
        base: request.base.clone(),
        note: request.note.clone(),
        unclaimed: request.unclaimed.clone(),
        progress: Progress {
            total,
            finished,
            queued,
            running,
        },
        units,
        inherited_task_ids: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::runs::{STATUS_ERRORED, STATUS_FAILED, STATUS_SUPERSEDED};

    const MAP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      check: cargo check -p nucleos-core
      command: cargo test -p nucleos-core
    py:
      paths: ['**/*.py']
      command: pytest
      select: pytest -q -- {files}
      cache: false
";

    fn valid() -> MapState {
        MapState::Valid(crate::tests_map::parse(MAP).unwrap())
    }

    #[test]
    fn plan_groups_runs_the_named_groups_whole_and_skips_the_ones_the_map_lacks() {
        let names = vec!["core".to_owned(), "gone".to_owned(), "core".to_owned()];
        let plan = plan_groups(&valid(), Kind::Test, &names).unwrap();
        assert_eq!(plan.units.len(), 2, "a repeated name is one unit");
        assert_eq!(plan.units[0].group.as_deref(), Some("core"));
        assert_eq!(plan.units[0].argv, ["cargo", "test", "-p", "nucleos-core"]); // the group's `command`, not `select`
        assert!(!plan.units[0].cacheable);
        assert!(
            plan.units[1]
                .skipped
                .as_deref()
                .unwrap()
                .contains("not in the map")
        );
        assert!(
            plan_groups(&MapState::Absent, Kind::Test, &names)
                .unwrap()
                .units
                .is_empty()
        );
        assert!(matches!(
            plan_groups(&MapState::Invalid(vec!["x".into()]), Kind::Test, &names),
            Err(PlanError::InvalidMap(_))
        ));
    }

    #[test]
    fn plan_recheck_narrows_a_group_with_a_filter_select_and_skips_the_rest() {
        let map = MapState::Valid(
            crate::tests_map::parse(
                "version: 1\ntests:\n  groups:\n    core:\n      paths: [core/]\n      command: cargo nextest run\n      select: cargo nextest run -E {filter}\n      filters:\n        - paths: [core/a.rs]\n          expr: 'test(/^a::/)'\n    py:\n      paths: ['**/*.py']\n      command: pytest\n      select: pytest -q -- {files}\n",
            )
            .unwrap(),
        );
        let failed = vec![
            ("core".to_owned(), vec!["a::b".to_owned()]),
            ("py".to_owned(), vec!["t::x".to_owned()]),
            ("gone".to_owned(), vec!["t::y".to_owned()]),
        ];
        let plan = plan_recheck(&map, &failed).unwrap();
        assert_eq!(plan.units.len(), 1, "{:?}", plan.units);
        assert_eq!(plan.units[0].group.as_deref(), Some("core"));
        assert_eq!(
            plan.units[0].argv,
            ["cargo", "nextest", "run", "-E", "test(=a::b)"]
        );
        assert!(!plan.units[0].cacheable);
        assert!(plan_recheck(&map, &[]).unwrap().units.is_empty());
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    fn fillable(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    fn plan_with(
        map: &MapState,
        kind: Kind,
        scope: ScopeArg,
        changed: &[&str],
        gate: Option<&str>,
        full_allowed: bool,
    ) -> Result<Plan, PlanError> {
        plan(
            map,
            kind,
            scope,
            &paths(changed),
            &fillable(changed),
            gate,
            full_allowed,
            false,
        )
    }

    #[test]
    fn full_runs_the_gate_command_as_one_uncacheable_unit() {
        let plan = plan_with(
            &valid(),
            Kind::Test,
            ScopeArg::Full,
            &["core/a.rs"],
            Some("bash scripts/gates.sh all"),
            true,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        let unit = &plan.units[0];
        assert_eq!(unit.group, None);
        assert_eq!(unit.argv, ["bash", "scripts/gates.sh", "all"]);
        assert_eq!(unit.why, "gate_command");
        assert!(!unit.cacheable);
        assert!(plan.unclaimed.is_empty());
        assert_eq!(plan.note, None);
    }

    #[test]
    fn full_without_a_gate_command_is_refused() {
        for gate in [None, Some("   ")] {
            let result = plan_with(&valid(), Kind::Test, ScopeArg::Full, &[], gate, true);
            assert_eq!(result, Err(PlanError::NoGateCommand));
        }
    }

    #[test]
    fn full_is_refused_when_not_allowed() {
        let result = plan_with(
            &valid(),
            Kind::Test,
            ScopeArg::Full,
            &[],
            Some("make test"),
            false,
        );
        assert!(matches!(result, Err(PlanError::FullRefused(_))));
    }

    #[test]
    fn own_without_a_map_runs_nothing_and_says_so() {
        let plan = plan_with(
            &MapState::Absent,
            Kind::Test,
            ScopeArg::Own,
            &["a.rs"],
            Some("make test"),
            true,
        )
        .unwrap();
        assert!(plan.units.is_empty());
        assert!(plan.unclaimed.is_empty());
        assert_eq!(plan.note.as_deref(), Some(NO_MAP_OWN_NOTE));
    }

    #[test]
    fn scope_without_a_map_falls_back_to_the_gate_command() {
        let plan = plan_with(
            &MapState::Absent,
            Kind::Test,
            ScopeArg::Scope,
            &["a.rs"],
            Some("make test"),
            true,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].argv, ["make", "test"]);
        assert_eq!(plan.units[0].group, None);
        assert!(!plan.units[0].cacheable);
        assert!(plan.note.unwrap().contains("gate_command"));
    }

    #[test]
    fn scope_without_a_map_or_gate_command_is_refused() {
        let result = plan_with(
            &MapState::Absent,
            Kind::Test,
            ScopeArg::Scope,
            &["a.rs"],
            None,
            true,
        );
        assert_eq!(result, Err(PlanError::NoGateCommand));
    }

    #[test]
    fn an_invalid_map_is_refused_with_its_errors() {
        let map = MapState::Invalid(vec!["bad one".into(), "bad two".into()]);
        let result = plan_with(&map, Kind::Test, ScopeArg::Own, &["a.rs"], None, true);
        assert_eq!(
            result,
            Err(PlanError::InvalidMap(vec![
                "bad one".into(),
                "bad two".into()
            ]))
        );
    }

    #[test]
    fn test_kind_uses_the_filled_select_argv() {
        let plan = plan_with(
            &valid(),
            Kind::Test,
            ScopeArg::Own,
            &["tools/a.py"],
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].group.as_deref(), Some("py"));
        assert_eq!(plan.units[0].argv, ["pytest", "-q", "--", "./tools/a.py"]);
        assert_eq!(plan.units[0].why, "paths: tools/a.py");
        assert_eq!(plan.units[0].skipped, None);
    }

    const LEAF_MAP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo nextest run
      select: cargo nextest run -E {filter}
      filters:
        - paths: [core/src/a.rs]
          expr: 'test(/^a::/)'
    py:
      paths: ['**/*.py']
      command: pytest
  full_sweep: [scripts/gates.sh]
";

    fn leaf_plan(changed: &[&str], filters: bool) -> Plan {
        let map = MapState::Valid(crate::tests_map::parse(LEAF_MAP).unwrap());
        plan(
            &map,
            Kind::Test,
            ScopeArg::Scope,
            &paths(changed),
            &fillable(changed),
            None,
            true,
            filters,
        )
        .unwrap()
    }

    #[test]
    fn a_leaf_diff_in_one_filtered_module_runs_that_module_alone() {
        let narrow = leaf_plan(&["core/src/a.rs"], true);
        assert_eq!(narrow.units.len(), 1, "{:?}", narrow.units);
        assert_eq!(
            narrow.units[0].argv,
            ["cargo", "nextest", "run", "-E", "test(/^a::/)"]
        );
        // The final gate (no filters) of the same diff runs the group whole.
        let whole = leaf_plan(&["core/src/a.rs"], false);
        assert_eq!(whole.units[0].argv, ["cargo", "nextest", "run"]);
    }

    #[test]
    fn a_full_sweep_or_unclaimed_path_in_the_leaf_diff_widens_it_to_every_group() {
        for path in ["scripts/gates.sh", "docs/unclaimed.md"] {
            let wide = leaf_plan(&["core/src/a.rs", path], true);
            let mut groups: Vec<_> = wide
                .units
                .iter()
                .map(|unit| unit.group.clone().unwrap())
                .collect();
            groups.sort();
            assert_eq!(groups, ["core", "py"], "{path}");
            let core = wide
                .units
                .iter()
                .find(|unit| unit.group.as_deref() == Some("core"))
                .unwrap();
            assert_eq!(core.argv, ["cargo", "nextest", "run"], "{path}");
        }
    }

    #[test]
    fn a_narrow_unit_and_a_whole_unit_of_one_group_never_share_a_replay_key() {
        // The cache and the prior-run lookup key on the argv as well as the fingerprint, which the
        // narrowed and the whole run of the same group and tree share.
        let narrow = leaf_plan(&["core/src/a.rs"], true);
        let whole = leaf_plan(&["core/src/a.rs"], false);
        assert_ne!(narrow.units[0].argv, whole.units[0].argv);
    }

    #[test]
    fn check_kind_uses_the_groups_check_command() {
        let plan = plan_with(
            &valid(),
            Kind::Check,
            ScopeArg::Own,
            &["core/src/a.rs"],
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].group.as_deref(), Some("core"));
        assert_eq!(plan.units[0].argv, ["cargo", "check", "-p", "nucleos-core"]);
        assert!(plan.units[0].cacheable);
        assert_eq!(plan.units[0].skipped, None);
    }

    #[test]
    fn check_kind_skips_a_group_without_check() {
        let plan = plan_with(
            &valid(),
            Kind::Check,
            ScopeArg::Own,
            &["tools/a.py"],
            None,
            true,
        )
        .unwrap();
        let unit = &plan.units[0];
        assert!(unit.argv.is_empty());
        assert!(!unit.cacheable);
        assert_eq!(
            unit.skipped.as_deref(),
            Some("this group has no `check` command")
        );
    }

    #[test]
    fn a_group_with_cache_false_is_not_cacheable() {
        let plan = plan_with(
            &valid(),
            Kind::Test,
            ScopeArg::Own,
            &["tools/a.py", "core/src/a.rs"],
            None,
            true,
        )
        .unwrap();
        let cacheable = |name: &str| {
            plan.units
                .iter()
                .find(|unit| unit.group.as_deref() == Some(name))
                .unwrap()
                .cacheable
        };
        assert!(!cacheable("py"));
        assert!(cacheable("core"));
    }

    #[test]
    fn an_unclaimed_path_is_reported_and_runs_every_group() {
        let plan = plan_with(
            &valid(),
            Kind::Test,
            ScopeArg::Own,
            &["README.md"],
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.unclaimed, ["README.md"]);
        assert_eq!(plan.units.len(), 2);
        assert!(plan.units.iter().all(|unit| unit.why == "unclaimed paths"));
        assert!(plan.note.unwrap().starts_with("every group runs"));
    }

    #[test]
    fn a_core_only_change_plans_only_the_core_group() {
        let map = MapState::Valid(
            crate::tests_map::parse(
                "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo test -p nucleos-core
    shell:
      paths: [scripts/]
      command: bash scripts/test.sh
    sidecars:
      paths: [sidecars/]
      command: npm test
",
            )
            .unwrap(),
        );
        let plan = plan_with(
            &map,
            Kind::Test,
            ScopeArg::Own,
            &["core/src/a.rs"],
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].group.as_deref(), Some("core"));
        assert!(plan.unclaimed.is_empty());
        assert!(plan.note.is_none());
    }

    #[test]
    fn nothing_changed_plans_nothing() {
        let plan = plan_with(&valid(), Kind::Test, ScopeArg::Scope, &[], None, true).unwrap();
        assert!(plan.units.is_empty());
        assert_eq!(plan.note.as_deref(), Some(NOTHING_CHANGED_NOTE));
    }

    #[test]
    fn kind_and_scope_read_lowercase_json() {
        assert_eq!(
            serde_json::from_str::<Kind>("\"check\"").unwrap(),
            Kind::Check
        );
        assert_eq!(
            serde_json::from_str::<Kind>("\"test\"").unwrap(),
            Kind::Test
        );
        assert_eq!(
            serde_json::from_str::<ScopeArg>("\"own\"").unwrap(),
            ScopeArg::Own
        );
        assert_eq!(
            serde_json::from_str::<ScopeArg>("\"scope\"").unwrap(),
            ScopeArg::Scope
        );
        assert_eq!(
            serde_json::from_str::<ScopeArg>("\"full\"").unwrap(),
            ScopeArg::Full
        );
        assert!(serde_json::from_str::<Kind>("\"Check\"").is_err());
        assert_eq!(Kind::Check.as_str(), "check");
        assert_eq!(ScopeArg::Full.as_str(), "full");
    }

    fn unit(group: &str, run_id: Option<i64>) -> PlannedUnit {
        PlannedUnit {
            group: Some(group.to_string()),
            argv: vec!["run".into(), group.to_string()],
            why: "paths: a".into(),
            fingerprint: None,
            cacheable: true,
            run_id,
            cached_from: None,
            skipped: None,
        }
    }

    fn request(plan: Vec<PlannedUnit>) -> RequestRow {
        RequestRow {
            id: 7,
            project_id: "p".into(),
            worktree: "/w".into(),
            kind: "test".into(),
            scope: "own".into(),
            base: Some("main".into()),
            priority: 0,
            caller: "owner".into(),
            note: Some("a note".into()),
            unclaimed: vec!["x".into()],
            plan,
            created_at: "now".into(),
            inherited_task_ids: Vec::new(),
            classification: None,
            probe_outcome: None,
        }
    }

    fn state(id: i64, status: &str) -> State {
        State {
            id,
            status: status.to_string(),
            exit_code: None,
            duration_ms: Some(5),
            output_tail: Some("tail".into()),
            interruptions: 0,
            failed_tests: None,
        }
    }

    fn live(states: Vec<State>) -> HashMap<i64, State> {
        states.into_iter().map(|s| (s.id, s)).collect()
    }

    #[test]
    fn a_report_carries_the_failed_ids_and_files_only_when_known() {
        let mut failed = state(2, STATUS_FAILED);
        failed.failed_tests = Some(crate::verify::failures::Failures {
            tests: ["a::boom".to_owned()].into(),
            files: ["core/a.rs".to_owned()].into(),
        });
        let ticket = assemble(&request(vec![unit("core", Some(2))]), &live(vec![failed]));
        assert_eq!(
            ticket.units[0].failed_tests.as_deref(),
            Some(&["a::boom".to_owned()][..])
        );
        assert_eq!(ticket.units[0].failed_files, ["core/a.rs"]);
        assert!(ticket.inherited_task_ids.is_empty());
        let json = serde_json::to_value(&ticket.units[0]).unwrap();
        for absent in ["inherited", "pending", "not_inherited"] {
            assert!(
                json.get(absent).is_none(),
                "{absent} must be absent: {json}"
            );
        }
        let json = serde_json::to_value(&ticket).unwrap();
        assert!(json.get("inherited_task_ids").is_none(), "{json}");

        // A passed unit never reports ids.
        let passed = assemble(
            &request(vec![unit("core", Some(3))]),
            &live(vec![state(3, STATUS_PASSED)]),
        );
        assert_eq!(passed.units[0].failed_tests, None);
    }

    #[test]
    fn a_ticket_with_a_running_unit_is_not_done_and_names_it() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_PASSED), state(2, STATUS_RUNNING)]),
        );
        assert!(!ticket.done);
        assert_eq!(ticket.verdict, None);
        assert_eq!(ticket.progress.total, 2);
        assert_eq!(ticket.progress.finished, 1);
        assert_eq!(ticket.progress.queued, 0);
        assert_eq!(ticket.progress.running, ["py"]);
        assert_eq!(ticket.ticket, 7);
        assert_eq!(ticket.project_id, "p");
        assert_eq!(ticket.base.as_deref(), Some("main"));
        assert_eq!(ticket.note.as_deref(), Some("a note"));
        assert_eq!(ticket.unclaimed, ["x"]);
    }

    #[test]
    fn a_superseded_unit_makes_the_ticket_done_and_superseded_unless_a_unit_failed() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_PASSED), state(2, STATUS_SUPERSEDED)]),
        );
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("superseded"));
        assert_eq!(ticket.units[1].skipped_reason.as_deref(), Some("tail"));
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_FAILED), state(2, STATUS_SUPERSEDED)]),
        );
        assert_eq!(ticket.verdict.as_deref(), Some("failed"));
    }

    #[test]
    fn every_unit_passed_is_done_and_passed() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_PASSED), state(2, STATUS_PASSED)]),
        );
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("passed"));
        assert_eq!(ticket.progress.finished, 2);
    }

    #[test]
    fn one_failed_unit_fails_the_verdict_and_keeps_its_tail() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let mut failed = state(2, STATUS_FAILED);
        failed.exit_code = Some(1);
        let ticket = assemble(&request, &live(vec![state(1, STATUS_PASSED), failed]));
        assert_eq!(ticket.verdict.as_deref(), Some("failed"));
        assert_eq!(ticket.units[1].exit_code, Some(1));
        assert_eq!(ticket.units[1].output_tail.as_deref(), Some("tail"));
        assert_eq!(ticket.units[1].duration_ms, Some(5));
    }

    #[test]
    fn an_infra_unit_errors_the_verdict_keeps_its_tail_and_never_reads_as_failed() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_PASSED), state(2, STATUS_INFRA)]),
        );
        assert_eq!(ticket.verdict.as_deref(), Some("errored"));
        assert_eq!(ticket.units[1].status, STATUS_INFRA);
        assert_eq!(ticket.units[1].output_tail.as_deref(), Some("tail"));
        // A real red beside an infra unit is still a red.
        let mixed = assemble(
            &request,
            &live(vec![state(1, STATUS_FAILED), state(2, STATUS_INFRA)]),
        );
        assert_eq!(mixed.verdict.as_deref(), Some("failed"));
    }

    #[test]
    fn an_errored_unit_without_failures_errors_the_verdict() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(
            &request,
            &live(vec![state(1, STATUS_PASSED), state(2, STATUS_ERRORED)]),
        );
        assert_eq!(ticket.verdict.as_deref(), Some("errored"));
        assert_eq!(ticket.units[1].output_tail.as_deref(), Some("tail"));
    }

    #[test]
    fn a_cached_unit_counts_as_finished_and_passed() {
        let mut cached = unit("core", Some(9));
        cached.cached_from = Some(3);
        let ticket = assemble(&request(vec![cached]), &HashMap::new());
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("passed"));
        let report = &ticket.units[0];
        assert_eq!(report.status, STATUS_SKIPPED_CACHED);
        assert_eq!(report.duration_ms, None);
        assert_eq!(report.cached_from, Some(3));
        assert_eq!(
            report.skipped_reason.as_deref(),
            Some("a green run #3 over the same fingerprint is reused")
        );
    }

    #[test]
    fn a_skipped_unit_carries_its_reason() {
        let mut skipped = unit("py", None);
        skipped.skipped = Some("no check".into());
        let ticket = assemble(&request(vec![skipped]), &HashMap::new());
        assert!(ticket.done);
        assert_eq!(ticket.units[0].status, "skipped");
        assert_eq!(ticket.units[0].skipped_reason.as_deref(), Some("no check"));
        assert_eq!(ticket.verdict.as_deref(), Some("nothing_ran"));
    }

    #[test]
    fn an_empty_plan_is_done_with_nothing_ran() {
        let ticket = assemble(&request(Vec::new()), &HashMap::new());
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("nothing_ran"));
        assert_eq!(ticket.progress.total, 0);
    }

    #[test]
    fn a_missing_row_is_unknown_and_errors_the_verdict() {
        let request = request(vec![unit("core", Some(1)), unit("py", Some(2))]);
        let ticket = assemble(&request, &live(vec![state(1, STATUS_PASSED)]));
        assert_eq!(ticket.units[1].status, "unknown");
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("errored"));
    }

    #[test]
    fn passed_units_carry_no_output_tail() {
        let request = request(vec![unit("core", Some(1))]);
        let ticket = assemble(&request, &live(vec![state(1, STATUS_PASSED)]));
        assert_eq!(ticket.units[0].output_tail, None);
    }
}
