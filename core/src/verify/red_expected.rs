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
) -> anyhow::Result<bool> {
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
