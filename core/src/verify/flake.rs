//! A red that is not the branch's although the base is green: a test that also failed in other
//! worktrees in the last 24 hours, whose diffs do not touch the test's file. It extends `inherit::inherited_red`, the one place a
//! tree branch's gate asks "whose red is this?": the answer is the same `Inherited` verdict,
//! quarantined for that gate only. The red is filed in the one `master-red` incident (never a
//! `topic:flaky-*` ticket per test). Only a branch's own gate asks: the integrated tip's final
//! verify never does, so there the test counts again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::SqlitePool;

use crate::task_claims::{TaskKey, machine};
use crate::verify::failures;
use crate::verify::plan::Ticket;
use crate::verify::resolve;

/// How far back another worktree's red still counts.
pub const WINDOW_HOURS: i64 = 24;
/// How many other worktrees must have seen the same test fail.
pub const MIN_WORKTREES: usize = 2;
/// The newest failed rows read; older ones are outside any 24 h window on a busy machine anyway.
const ROWS_READ: i64 = 500;
/// Every git read of one decision shares this budget.
const GIT_BUDGET: Duration = Duration::from_secs(20);

/// What one other worktree reported failing inside the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elsewhere {
    pub worktree: String,
    pub tests: BTreeSet<String>,
    /// The files the failures pointed at (`Failures::files`).
    pub files: BTreeSet<String>,
}

/// The failed rows of the project's other worktrees finished inside the window, merged per worktree.
pub async fn recent_reds(
    pool: &SqlitePool,
    project_id: &str,
    own_worktree: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<Elsewhere>> {
    // Rows holding only an unnamed marker are left out here, so they take none of `ROWS_READ`.
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT worktree, failed_tests, finished_at FROM verify_runs \
         WHERE status = 'failed' AND failed_tests IS NOT NULL AND project_id = ? AND worktree != ? \
         AND EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(failed_tests) THEN failed_tests \
         ELSE '{}' END, '$.tests') WHERE value NOT GLOB 'unnamed:[^:]*') \
         ORDER BY id DESC LIMIT ?",
    )
    .bind(project_id)
    .bind(own_worktree)
    .bind(ROWS_READ)
    .fetch_all(pool)
    .await?;
    let since = now - chrono::Duration::hours(WINDOW_HOURS);
    let mut by_worktree: BTreeMap<String, Elsewhere> = BTreeMap::new();
    for (worktree, json, finished_at) in rows {
        let recent = finished_at
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .is_some_and(|at| at >= since);
        let Some(failures) = failures::named_from_json(&json) else {
            continue;
        };
        if !recent {
            continue;
        }
        let entry = by_worktree
            .entry(worktree.clone())
            .or_insert_with(|| Elsewhere {
                worktree,
                tests: BTreeSet::new(),
                files: BTreeSet::new(),
            });
        entry.tests.extend(failures.tests);
        entry.files.extend(failures.files);
    }
    Ok(by_worktree.into_values().collect())
}

/// Whether every one of `failed` failed in at least [`MIN_WORKTREES`] of `others` (distinct
/// worktrees, already filtered to those whose diff leaves the test's file alone).
pub fn failed_elsewhere(failed: &BTreeSet<String>, others: &[Elsewhere]) -> bool {
    !failed.is_empty()
        && failed.iter().all(|id| {
            others
                .iter()
                .filter(|other| other.tests.contains(id))
                .count()
                >= MIN_WORKTREES
        })
}

/// Whether a diff touches any of the failure files. A runner may print a path relative to a crate,
/// so a suffix match on a path boundary counts too: when in doubt the diff touches.
fn touches(changed: &[String], files: &BTreeSet<String>) -> bool {
    changed.iter().any(|path| {
        files.iter().any(|file| {
            path == file
                || path.ends_with(&format!("/{file}"))
                || file.ends_with(&format!("/{path}"))
        })
    })
}

/// The note of a quarantine, when every failed test of the branch's red also failed in at least two
/// other worktrees (diffs clear of the test's file) in the last 24 h. Files it in the one
/// `master-red` incident first; an incident that cannot be opened leaves the red the branch's, so
/// nothing is quarantined unseen. Nothing is answered when the base or a diff is unreadable.
pub async fn quarantine_note(
    pool: &SqlitePool,
    ticket: &Ticket,
    failed: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> Option<String> {
    let base = ticket.base.clone()?;
    let mut others = recent_reds(pool, &ticket.project_id, &ticket.worktree, now)
        .await
        .inspect_err(|error| tracing::warn!(%error, "verify: cannot read other worktrees' reds"))
        .ok()?;
    others.retain(|other| !other.tests.is_disjoint(failed));
    if others.len() < MIN_WORKTREES {
        return None;
    }
    let deadline = Instant::now() + GIT_BUDGET;
    let own_changed = resolve::changed_paths(Path::new(&ticket.worktree), &base, deadline)
        .await
        .ok()?;
    let mut clear = Vec::new();
    for other in others {
        // No file named: nothing proves the diffs stay clear of the test, so it is no evidence.
        if other.files.is_empty() || touches(&own_changed, &other.files) {
            continue;
        }
        let Ok(changed) = resolve::changed_paths(Path::new(&other.worktree), &base, deadline).await
        else {
            continue;
        };
        if !touches(&changed, &other.files) {
            clear.push(other);
        }
    }
    if !failed_elsewhere(failed, &clear) {
        return None;
    }
    let task = open_incident(pool, &ticket.project_id, failed, &clear, now)
        .await
        .inspect_err(|error| tracing::warn!(%error, "verify: cannot open the master-red incident"))
        .ok()?;
    Some(format!(
        "quarantined for this gate: every failed test also failed in at least {MIN_WORKTREES} other \
         worktrees in the last {WINDOW_HOURS} h whose diffs do not touch it (master-red incident #{}); \
         it counts again at the integrated tip",
        task.id
    ))
}

/// The one `master-red` incident of the project (one live per key), never a `topic:flaky-*` ticket
/// per test: the gate's cross-branch opener files the same red there, so a ticket per test would
/// duplicate it. A live incident only gains a report.
async fn open_incident(
    pool: &SqlitePool,
    project_id: &str,
    failed: &BTreeSet<String>,
    clear: &[Elsewhere],
    now: DateTime<Utc>,
) -> sqlx::Result<crate::task_claims::TaskRow> {
    let tests: Vec<&str> = failed.iter().map(String::as_str).collect();
    let files: Vec<String> = clear
        .iter()
        .flat_map(|other| other.files.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let worktrees: Vec<&str> = clear.iter().map(|other| other.worktree.as_str()).collect();
    let detail = json!({
        "tests": tests,
        "worktrees": worktrees,
        "window_hours": WINDOW_HOURS,
        "quarantined_for": "branch gates; counts again at the integrated tip",
    });
    let title = format!(
        "{} failed in {} worktrees whose diffs do not touch them",
        tests.join(", "),
        worktrees.len()
    );
    machine::open_machine_ticket(
        pool,
        project_id,
        TaskKey::master_red(),
        title,
        detail,
        files,
        now,
    )
    .await
}

pub mod red_expected {
    //! The RED half of RED/GREEN at the gate: a leaf that writes tests declares
    //! `red_expected: [<test names>]` in its report, and a gate red on exactly those tests is the
    //! outcome it asked for.
    //!
    //! A declared name matches a failed test only when it is, character for character, the id the
    //! runner printed (what `verify::failures` extracts and `verify_status` shows):
    //!
    //! - cargo test and nextest: the test path, `module::tests::name`, with no crate or binary name;
    //! - pytest: the node id, `tests/test_a.py::test_b[param]`;
    //! - vitest: `file > suite > test`;
    //! - go: `package.TestName`.
    //!
    //! Nothing is matched by suffix, prefix or case: a short name could stand for a test the leaf never
    //! wrote.

    use std::collections::BTreeSet;

    use sqlx::SqlitePool;

    use crate::verify::inherit;

    const KEY: &str = "red_expected:";

    /// The test names `report` declares, sorted and without repeats; empty when it declares none.
    ///
    /// Every `red_expected: [...]` in the report counts, over one line or several. Names are separated
    /// by commas outside brackets, so a pytest parameter list stays whole; a name that holds a comma of
    /// its own goes in quotes or backticks. The `<test names>` placeholder of the rule's own text is not
    /// a name, and a list that never closes declares nothing.
    #[allow(dead_code)] // The tree gate is its caller, and is not wired yet.
    pub fn parse(report: &str) -> Vec<String> {
        let mut names = BTreeSet::new();
        for (at, _) in report.match_indices(KEY) {
            let after = report[at + KEY.len()..].trim_start();
            if let Some(list) = after.strip_prefix('[').and_then(items) {
                names.extend(list);
            }
        }
        names.into_iter().collect()
    }

    /// The names of a list whose `[` was already read, or `None` when it never closes.
    fn items(list: &str) -> Option<Vec<String>> {
        let mut found = Vec::new();
        let mut item = String::new();
        let mut depth = 0usize;
        // A quote only opens at the start of a name: the apostrophe in "doesn't" is part of one.
        let mut quote = None;
        for c in list.chars() {
            match (quote, c) {
                (Some(open), _) if c == open => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'' | '`') if item.trim().is_empty() => quote = Some(c),
                (None, '[') => depth += 1,
                (None, ']') if depth > 0 => depth -= 1,
                (None, ']') => {
                    push(&mut found, &item);
                    return Some(found);
                }
                (None, ',') if depth == 0 => {
                    push(&mut found, &item);
                    item.clear();
                    continue;
                }
                _ => {}
            }
            item.push(c);
        }
        None
    }

    fn push(found: &mut Vec<String>, item: &str) {
        let item = item.trim();
        let name = ['"', '\'', '`']
            .iter()
            .find_map(|&q| item.strip_prefix(q)?.strip_suffix(q))
            .unwrap_or(item)
            .trim();
        let placeholder = name.starts_with('<') && name.ends_with('>');
        if !name.is_empty() && !placeholder {
            found.push(name.to_owned());
        }
    }

    /// Whether verify `ticket` is red on exactly the tests in `expected`.
    ///
    /// True only when `expected` is not empty, the ticket is done and failed, no unit is errored,
    /// infra, unknown or superseded, every failed unit named its tests, and the failed ids of all units
    /// together are the same set as `expected`: one failure more or one fewer is false. A ticket that
    /// does not exist is false.
    #[allow(dead_code)] // The tree gate is its caller, and is not wired yet.
    pub async fn red_on_exactly(
        pool: &SqlitePool,
        ticket: i64,
        expected: &[String],
    ) -> sqlx::Result<bool> {
        if expected.is_empty() {
            return Ok(false);
        }
        // No executor and no classification: asking must not start or file anything.
        let Some((ticket, _)) = crate::verify::read_ticket_with(pool, None, ticket, false).await?
        else {
            return Ok(false);
        };
        let expected: BTreeSet<String> = expected.iter().cloned().collect();
        Ok(inherit::failed_test_ids(&ticket).is_some_and(|failed| failed == expected))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::verify::failures::Failures;
        use crate::verify::runs::{self, Request};
        use crate::verify::store::{self, PlannedUnit};

        fn names(items: &[&str]) -> Vec<String> {
            items.iter().map(|item| (*item).to_owned()).collect()
        }

        /// A finished ticket with one unit per `(status, failed test ids)`; no ids is a unit whose
        /// output named no test.
        async fn ticket(pool: &SqlitePool, units: &[(&str, &[&str])]) -> i64 {
            let request = store::insert_request(
                pool,
                &store::NewRequest {
                    project_id: "p",
                    worktree: "/wt",
                    kind: "test",
                    scope: "scope",
                    base: None,
                    priority: 2,
                    caller: "job:1",
                    note: None,
                    unclaimed: &[],
                },
            )
            .await
            .unwrap();
            let mut planned = Vec::new();
            for (index, (status, tests)) in units.iter().enumerate() {
                let group = format!("g{index}");
                let argv = vec!["run".to_owned(), group.clone()];
                let fingerprint = format!("fp-{request}-{index}");
                let id = runs::enqueue(
                    pool,
                    &Request {
                        project_id: Some("p".to_owned()),
                        worktree: "/wt".to_owned(),
                        scope: "scope".to_owned(),
                        origin: runs::ORIGIN_VERIFY.to_owned(),
                        origin_id: Some(request),
                        requested_by: "scope".to_owned(),
                        group_name: Some(group.clone()),
                        kind: Some("test".to_owned()),
                        argv: argv.clone(),
                        fingerprint: Some(fingerprint.clone()),
                        priority: 2,
                        weight: 1,
                        timeout_ms: 600_000,
                    },
                    100,
                )
                .await
                .unwrap()
                .id;
                runs::claim(pool, id).await.unwrap().unwrap();
                if !tests.is_empty() {
                    let failures = Failures {
                        tests: tests.iter().map(|test| (*test).to_owned()).collect(),
                        files: BTreeSet::new(),
                    };
                    runs::set_failed_tests(pool, id, &failures).await.unwrap();
                }
                runs::finish(pool, id, status, Some(1), 1, None)
                    .await
                    .unwrap();
                planned.push(PlannedUnit {
                    group: Some(group),
                    argv,
                    why: "paths: a".to_owned(),
                    fingerprint: Some(fingerprint),
                    cacheable: true,
                    run_id: Some(id),
                    cached_from: None,
                    skipped: None,
                });
            }
            store::set_plan(pool, request, &planned).await.unwrap();
            request
        }

        async fn red_on(units: &[(&str, &[&str])], expected: &[&str]) -> bool {
            let pool = crate::testdb::fresh_pool().await;
            let ticket = ticket(&pool, units).await;
            red_on_exactly(&pool, ticket, &names(expected))
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_gate_red_on_the_declared_tests_over_several_units_is_exact() {
            let units: &[(&str, &[&str])] = &[
                (runs::STATUS_FAILED, &["a::t"]),
                (runs::STATUS_FAILED, &["b::u"]),
                (runs::STATUS_PASSED, &[]),
            ];
            assert!(red_on(units, &["b::u", "a::t"]).await);
        }

        #[tokio::test]
        async fn an_extra_failure_is_not_exact() {
            let units: &[(&str, &[&str])] = &[(runs::STATUS_FAILED, &["a::t", "b::u"])];
            assert!(!red_on(units, &["a::t"]).await);
        }

        #[tokio::test]
        async fn a_declared_test_that_did_not_fail_is_not_exact() {
            let units: &[(&str, &[&str])] = &[(runs::STATUS_FAILED, &["a::t"])];
            assert!(!red_on(units, &["a::t", "b::u"]).await);
        }

        #[tokio::test]
        async fn an_errored_unit_beside_the_expected_red_is_not_exact() {
            let units: &[(&str, &[&str])] = &[
                (runs::STATUS_FAILED, &["a::t"]),
                (runs::STATUS_ERRORED, &[]),
            ];
            assert!(!red_on(units, &["a::t"]).await);
        }

        #[tokio::test]
        async fn a_failed_unit_that_named_no_test_is_not_exact() {
            let units: &[(&str, &[&str])] =
                &[(runs::STATUS_FAILED, &["a::t"]), (runs::STATUS_FAILED, &[])];
            assert!(!red_on(units, &["a::t"]).await);
            // Declaring the marker itself does not turn it into a test.
            assert!(!red_on(units, &["a::t", "unnamed:g1"]).await);
        }

        #[tokio::test]
        async fn nothing_declared_or_no_ticket_is_not_exact() {
            let units: &[(&str, &[&str])] = &[(runs::STATUS_FAILED, &["a::t"])];
            assert!(!red_on(units, &[]).await);
            let pool = crate::testdb::fresh_pool().await;
            assert!(!red_on_exactly(&pool, 999, &names(&["a::t"])).await.unwrap());
        }

        #[test]
        fn a_report_declares_its_names() {
            let report = "Done.\nred_expected: [a::tests::t, `b::u`, \"c::v\"]\n";
            assert_eq!(parse(report), names(&["a::tests::t", "b::u", "c::v"]));
            let wrapped = "`red_expected: [\n  b::u,\n  a::t,\n  a::t,\n]`";
            assert_eq!(parse(wrapped), names(&["a::t", "b::u"]));
        }

        #[test]
        fn brackets_quotes_and_apostrophes_stay_in_the_name() {
            let report = "red_expected: [tests/test_a.py::test_b[1,2], \
                          a.test.ts > it doesn't crash, 'b.test.ts > keeps a, b']";
            assert_eq!(
                parse(report),
                names(&[
                    "a.test.ts > it doesn't crash",
                    "b.test.ts > keeps a, b",
                    "tests/test_a.py::test_b[1,2]",
                ])
            );
        }

        #[test]
        fn a_report_without_a_declaration_declares_nothing() {
            for report in [
                "all green",
                "red_expected: []",
                "close with `red_expected: [<test names>]` in your report",
                "red_expected: [a::t",
                "red_expected: none",
            ] {
                assert!(parse(report).is_empty(), "{report}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::failures::Failures;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn elsewhere(worktree: &str, tests: &[&str]) -> Elsewhere {
        Elsewhere {
            worktree: worktree.to_owned(),
            tests: set(tests),
            files: set(&["core/src/a.rs"]),
        }
    }

    #[test]
    fn two_other_worktrees_with_the_test_make_it_a_flake() {
        let others = [
            elsewhere("w1", &["a::t"]),
            elsewhere("w2", &["a::t", "b::u"]),
        ];
        assert!(failed_elsewhere(&set(&["a::t"]), &others));
    }

    #[test]
    fn one_other_worktree_is_not_enough() {
        let others = [elsewhere("w1", &["a::t"]), elsewhere("w2", &["b::u"])];
        assert!(!failed_elsewhere(&set(&["a::t"]), &others));
    }

    #[test]
    fn every_failed_test_needs_its_two_worktrees() {
        let others = [
            elsewhere("w1", &["a::t", "a::mine"]),
            elsewhere("w2", &["a::t"]),
        ];
        assert!(!failed_elsewhere(&set(&["a::t", "a::mine"]), &others));
        assert!(!failed_elsewhere(&BTreeSet::new(), &others));
    }

    #[test]
    fn a_diff_touches_a_file_by_path_or_by_suffix() {
        let files = set(&["src/a.rs"]);
        assert!(touches(&["src/a.rs".to_owned()], &files));
        assert!(touches(&["core/src/a.rs".to_owned()], &files));
        assert!(!touches(&["core/src/b.rs".to_owned()], &files));
        assert!(!touches(&[], &files));
    }

    #[tokio::test]
    async fn cross_branch_reds_open_one_master_red_incident_not_flaky_tickets() {
        let pool = crate::testdb::fresh_pool().await;
        let clear = [
            elsewhere("w1", &["a::t", "b::u"]),
            elsewhere("w2", &["a::t", "b::u"]),
        ];
        let now = Utc::now();
        let first = open_incident(&pool, "p", &set(&["a::t", "b::u"]), &clear, now)
            .await
            .unwrap();
        let second = open_incident(&pool, "p", &set(&["a::t"]), &clear, now)
            .await
            .unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.key.as_str(), TaskKey::master_red().as_str());
    }

    #[tokio::test]
    async fn an_incident_without_failure_files_is_still_master_red_not_flaky() {
        let pool = crate::testdb::fresh_pool().await;
        let clear = [
            Elsewhere {
                files: BTreeSet::new(),
                ..elsewhere("w1", &["a::t"])
            },
            Elsewhere {
                files: BTreeSet::new(),
                ..elsewhere("w2", &["a::t"])
            },
        ];
        let task = open_incident(&pool, "p", &set(&["a::t"]), &clear, Utc::now())
            .await
            .unwrap();
        assert_eq!(task.key.as_str(), TaskKey::master_red().as_str());
        assert!(!task.key.as_str().contains("flaky"));
    }

    async fn seed(pool: &SqlitePool, worktree: &str, tests: &[&str], finished_at: DateTime<Utc>) {
        let failures = Failures {
            tests: set(tests),
            files: set(&["core/src/a.rs"]),
        };
        let id = sqlx::query(
            "INSERT INTO verify_runs (project_id, worktree, scope, origin, requested_by, argv, \
             status, finished_at) VALUES ('p', ?, 'scope', 'verify', 'job', 'x', 'failed', ?)",
        )
        .bind(worktree)
        .bind(finished_at.to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        crate::verify::runs::set_failed_tests(pool, id, &failures)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn recent_reds_merges_per_other_worktree_inside_the_window() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        seed(&pool, "w1", &["a::t"], now - chrono::Duration::hours(1)).await;
        seed(&pool, "w1", &["a::u"], now - chrono::Duration::hours(2)).await;
        seed(&pool, "w2", &["a::t"], now - chrono::Duration::hours(23)).await;
        seed(&pool, "old", &["a::t"], now - chrono::Duration::hours(25)).await;
        seed(&pool, "own", &["a::t"], now).await;

        let reds = recent_reds(&pool, "p", "own", now).await.unwrap();

        let names: Vec<&str> = reds.iter().map(|red| red.worktree.as_str()).collect();
        assert_eq!(names, ["w1", "w2"]);
        assert_eq!(reds[0].tests, set(&["a::t", "a::u"]));
        assert!(failed_elsewhere(&set(&["a::t"]), &reds));
    }

    #[tokio::test]
    async fn a_red_that_named_no_test_is_not_a_red_elsewhere() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        seed(&pool, "w1", &["unnamed:core"], now).await;
        seed(&pool, "w2", &["unnamed::a_real_test"], now).await;

        let reds = recent_reds(&pool, "p", "own", now).await.unwrap();

        let names: Vec<&str> = reds.iter().map(|red| red.worktree.as_str()).collect();
        assert_eq!(names, ["w2"]);
        assert_eq!(reds[0].tests, set(&["unnamed::a_real_test"]));
    }

    #[tokio::test]
    async fn another_project_s_reds_do_not_count() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        seed(&pool, "w1", &["a::t"], now).await;
        assert!(
            recent_reds(&pool, "q", "own", now)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
