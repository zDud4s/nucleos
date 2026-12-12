//! The branch gate submits one ticket per HEAD and reads a late verdict on a later call.

use std::sync::Mutex;
use std::time::Duration;

use super::driver::{GateVerdict, NotMeasured};
use super::gate::{
    GateIo, Stored, failed_tests_of, gate_at_head, gate_compiled_then_tested,
    gate_rechecked_then_tested, inherit_since,
};
use super::model::Branch;
use super::red_declared::{declare, names_for};
use crate::verify::plan::{Progress, Ticket, UnitReport};

const WAIT: Duration = Duration::from_millis(1);

fn ticket(id: i64, done: bool, verdict: Option<&str>) -> Ticket {
    Ticket {
        ticket: id,
        done,
        verdict: verdict.map(str::to_owned),
        project_id: "p".to_owned(),
        worktree: "w".to_owned(),
        kind: "test".to_owned(),
        scope: "scope".to_owned(),
        base: None,
        note: None,
        unclaimed: Vec::new(),
        progress: Progress {
            total: 1,
            finished: 0,
            queued: 1,
            running: Vec::new(),
        },
        units: Vec::new(),
        inherited_task_ids: Vec::new(),
    }
}

/// One scripted queue: the ticket the "queue" holds now, and how often a unit was submitted.
#[derive(Default)]
struct Fake {
    stored: Mutex<Option<Stored>>,
    current: Mutex<Option<Ticket>>,
    submitted: Mutex<Vec<i64>>,
    /// What `inherited` answers for a red: the base's incident, when the base has the same red.
    inherited: Mutex<Option<String>>,
    afresh: Mutex<Option<String>>,
    /// The `force` of each submission, in order.
    forced: Mutex<Vec<bool>>,
    /// The branch that holds the `red_expected` declaration, when there is one.
    declared: Mutex<Option<Branch>>,
    /// The tests a red ticket failed.
    failed: Mutex<Vec<String>>,
    /// Makes `red_as_expected` answer an error.
    comparison_breaks: Mutex<bool>,
}

impl Fake {
    fn set(&self, ticket: Ticket) {
        *self.current.lock().unwrap() = Some(ticket);
    }
    fn submits(&self) -> usize {
        self.submitted.lock().unwrap().len()
    }
    /// A queue whose red tickets fail `failed`, on a branch that declared `expected` for `h1`.
    fn declaring(expected: &[&str], failed: &[&str]) -> Self {
        let owned = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let mut branch = Branch::new("b", &[], "l", None);
        declare(&mut branch, "1", &owned(expected), "h1");
        let fake = Fake::default();
        *fake.declared.lock().unwrap() = Some(branch);
        *fake.failed.lock().unwrap() = owned(failed);
        fake
    }
}

impl GateIo for Fake {
    async fn stored(&self) -> Result<Option<Stored>, String> {
        Ok(self.stored.lock().unwrap().clone())
    }
    async fn remember(&self, stored: Option<Stored>) -> Result<(), String> {
        *self.stored.lock().unwrap() = stored;
        Ok(())
    }
    async fn read(&self, _id: i64) -> Result<Option<Ticket>, String> {
        Ok(self.current.lock().unwrap().clone())
    }
    async fn wait(&self, _id: i64, _wait: Duration) -> Result<Option<Ticket>, String> {
        Ok(self.current.lock().unwrap().clone())
    }
    async fn inherited(&self, _ticket: &Ticket) -> Option<String> {
        self.inherited.lock().unwrap().clone()
    }
    async fn red_as_expected(&self, _ticket: &Ticket, head: &str) -> Result<bool, String> {
        if *self.comparison_breaks.lock().unwrap() {
            return Err("database is locked".to_owned());
        }
        let declared = self.declared.lock().unwrap();
        let names = declared.as_ref().map(|branch| names_for(branch, head));
        Ok(names.is_some_and(|names| !names.is_empty() && names == *self.failed.lock().unwrap()))
    }
    async fn afresh_head(&self) -> Result<Option<String>, String> {
        Ok(self.afresh.lock().unwrap().clone())
    }
    async fn remember_afresh(&self, head: Option<String>) -> Result<(), String> {
        *self.afresh.lock().unwrap() = head;
        Ok(())
    }
    async fn submit(&self, force: bool) -> Result<i64, String> {
        self.forced.lock().unwrap().push(force);
        let id = 100 + self.submits() as i64;
        self.submitted.lock().unwrap().push(id);
        self.set(ticket(id, false, None));
        Ok(id)
    }
}

#[tokio::test]
async fn a_head_that_does_not_compile_is_red_before_any_test_is_submitted() {
    let check = Fake::default();
    let test = Fake::default();
    assert!(
        gate_compiled_then_tested(&check, &test, "h1", WAIT)
            .await
            .is_err()
    );
    check.set(ticket(100, true, Some("failed")));
    let verdict = gate_compiled_then_tested(&check, &test, "h1", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
    assert_eq!(
        test.submits(),
        0,
        "no test is spent on a head that does not build"
    );
}

#[tokio::test]
async fn a_head_that_compiles_goes_on_to_its_tests() {
    let check = Fake::default();
    let test = Fake::default();
    assert!(
        gate_compiled_then_tested(&check, &test, "h1", WAIT)
            .await
            .is_err()
    );
    check.set(ticket(100, true, Some("passed")));
    assert!(
        gate_compiled_then_tested(&check, &test, "h1", WAIT)
            .await
            .is_err()
    );
    assert_eq!(test.submits(), 1);
    test.set(ticket(100, true, Some("failed")));
    let verdict = gate_compiled_then_tested(&check, &test, "h1", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
}

fn failed_unit(group: &str, tests: Option<&[&str]>, inherited: Option<&str>) -> UnitReport {
    UnitReport {
        group: Some(group.to_owned()),
        argv: Vec::new(),
        why: String::new(),
        status: "failed".to_owned(),
        duration_ms: None,
        exit_code: Some(1),
        output_tail: None,
        skipped_reason: None,
        run_id: None,
        cached_from: None,
        already_failing: None,
        failed_tests: tests.map(|t| t.iter().map(|s| (*s).to_owned()).collect()),
        failed_files: Vec::new(),
        inherited: inherited.map(str::to_owned),
        pending: None,
        not_inherited: None,
    }
}

#[test]
fn the_failed_tests_of_a_red_ticket_are_its_own_ids_grouped_and_deduplicated() {
    let mut red = ticket(1, true, Some("failed"));
    red.units = vec![
        failed_unit("core", Some(&["b::t", "a::t"]), None),
        failed_unit("core", Some(&["a::t"]), None),
        failed_unit("py", None, None),
        failed_unit("shell", Some(&["x::y"]), Some("incident #3")),
    ];
    assert_eq!(
        failed_tests_of(&red),
        vec![(
            "core".to_owned(),
            vec!["a::t".to_owned(), "b::t".to_owned()]
        )]
    );
}

#[tokio::test]
async fn a_fix_regate_rechecks_the_failed_tests_before_the_scope_tests() {
    let check = Fake::default();
    let recheck = Fake::default();
    let test = Fake::default();
    let go = || gate_rechecked_then_tested(&check, &recheck, &test, "h2", WAIT);
    assert!(go().await.is_err());
    check.set(ticket(100, true, Some("passed")));
    assert!(go().await.is_err());
    assert_eq!(recheck.submits(), 1);
    assert_eq!(test.submits(), 0, "the scope waits for the recheck");

    // The recheck is still red: the fix is not done, and the scope is never spent.
    recheck.set(ticket(100, true, Some("failed")));
    let verdict = go().await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
    assert_eq!(test.submits(), 0);

    // A later fix passes the recheck, and only then the scope's tests are submitted.
    assert!(go().await.is_err());
    recheck.set(ticket(101, true, Some("passed")));
    assert!(go().await.is_err());
    assert_eq!(test.submits(), 1);
}

#[tokio::test]
async fn a_recheck_that_ran_nothing_goes_on_to_the_scope_tests() {
    let (check, recheck, test) = (Fake::default(), Fake::default(), Fake::default());
    let go = || gate_rechecked_then_tested(&check, &recheck, &test, "h2", WAIT);
    assert!(go().await.is_err());
    check.set(ticket(100, true, Some("nothing_ran")));
    assert!(go().await.is_err());
    recheck.set(ticket(100, true, Some("nothing_ran")));
    assert!(go().await.is_err());
    assert_eq!(test.submits(), 1);
}

#[tokio::test]
async fn a_diff_no_check_selects_still_reaches_its_tests() {
    let check = Fake::default();
    let test = Fake::default();
    assert!(
        gate_compiled_then_tested(&check, &test, "h1", WAIT)
            .await
            .is_err()
    );
    check.set(ticket(100, true, Some("nothing_ran")));
    assert!(
        gate_compiled_then_tested(&check, &test, "h1", WAIT)
            .await
            .is_err()
    );
    assert_eq!(test.submits(), 1);
}

#[tokio::test]
async fn a_gate_that_outlasts_the_wait_is_not_submitted_again() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert_eq!(fake.submits(), 1, "one unit in flight per branch and HEAD");
}

#[tokio::test]
async fn a_late_red_verdict_is_recorded_on_the_next_call() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
    assert_eq!(fake.submits(), 1);
}

#[tokio::test]
async fn a_red_the_base_already_has_is_inherited_not_the_branch_s() {
    let fake = Fake::default();
    *fake.inherited.lock().unwrap() = Some("incident #4".to_owned());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Inherited {
            note: "incident #4".to_owned()
        })
    );
    assert_eq!(fake.submits(), 1);
}

#[tokio::test]
async fn a_red_on_exactly_the_declared_tests_is_a_success() {
    let fake = Fake::declaring(&["a::t"], &["a::t"]);
    // The success comes first: the base's incident is not asked.
    *fake.inherited.lock().unwrap() = Some("incident #4".to_owned());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green),
        "a re-gate of that HEAD reads the same success"
    );
    assert_eq!(fake.submits(), 1);
    assert_eq!(*fake.afresh.lock().unwrap(), None);
}

#[tokio::test]
async fn a_red_that_is_not_exactly_the_declared_tests_stays_red() {
    let fake = Fake::declaring(&["a::t"], &["a::t", "b::u"]);
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
}

#[tokio::test]
async fn a_red_that_is_not_the_declared_one_still_reaches_the_inherited_check() {
    let fake = Fake::declaring(&["a::t"], &["b::u"]);
    *fake.inherited.lock().unwrap() = Some("incident #4".to_owned());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Inherited {
            note: "incident #4".to_owned()
        })
    );
}

#[tokio::test]
async fn a_comparison_that_fails_leaves_the_red() {
    let fake = Fake::declaring(&["a::t"], &["a::t"]);
    *fake.comparison_breaks.lock().unwrap() = true;
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
}

#[tokio::test]
async fn the_declaration_does_not_cover_the_next_commit() {
    let fake = Fake::declaring(&["a::t"], &["a::t"]);
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    // The implementation commit: its tests must be plainly green.
    assert!(gate_at_head(&fake, "h2", WAIT).await.is_err());
    fake.set(ticket(101, true, Some("failed")));
    let verdict = gate_at_head(&fake, "h2", WAIT).await;
    assert!(
        matches!(verdict, Ok(GateVerdict::Red { .. })),
        "{verdict:?}"
    );
    assert!(gate_at_head(&fake, "h2", WAIT).await.is_err());
    fake.set(ticket(102, true, Some("passed")));
    assert_eq!(
        gate_at_head(&fake, "h2", WAIT).await,
        Ok(GateVerdict::Green)
    );
}

#[tokio::test]
async fn a_green_is_never_asked_whether_it_is_inherited() {
    let fake = Fake::default();
    *fake.inherited.lock().unwrap() = Some("incident #4".to_owned());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("passed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
}

#[tokio::test]
async fn a_late_green_verdict_is_recorded_on_the_next_call() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("passed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    assert_eq!(fake.submits(), 1);
}

#[tokio::test]
async fn a_unit_that_ended_without_measuring_allows_a_fresh_one() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("errored")));
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert_eq!(fake.submits(), 2);
}

#[tokio::test]
async fn a_waiter_on_a_superseded_ticket_is_told_to_wait_for_the_newer_gate() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("superseded")));
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    // Waiting, never a counted failed attempt: the caller's own newer ticket answers.
    assert_eq!(fake.submits(), 2, "a fresh unit replaces it");
    assert!(
        matches!(&verdict, Err(NotMeasured::Running(reason)) if reason.contains("superseded")),
        "{verdict:?}"
    );
}

#[tokio::test]
async fn a_ticket_still_running_is_answered_as_running() {
    let fake = Fake::default();
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Err(NotMeasured::Running(_))),
        "a ticket still in flight is no failure: {verdict:?}"
    );
}

#[tokio::test]
async fn a_ticket_that_selected_no_unit_is_a_verdict() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("nothing_ran")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::NothingRan)
    );
    assert_eq!(
        fake.submits(),
        1,
        "a ticket that ran nothing is not resubmitted"
    );
}

#[tokio::test]
async fn a_ticket_that_ended_without_measuring_is_a_failure_reported_once() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("errored")));
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Err(NotMeasured::Failed(_))),
        "the ended ticket is reported, while its fresh unit runs: {verdict:?}"
    );
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Err(NotMeasured::Running(_))),
        "the fresh unit is only waited on: {verdict:?}"
    );
    assert_eq!(fake.submits(), 2);
}

#[tokio::test]
async fn a_remembered_ticket_that_vanished_is_a_failure_and_gets_a_fresh_unit() {
    // The branch remembers ticket 683, and the daemon answers `no ticket 683`.
    let fake = Fake::default();
    fake.remember(Some(Stored {
        ticket: 683,
        head: "h1".to_owned(),
    }))
    .await
    .unwrap();
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    match &verdict {
        Err(NotMeasured::Failed(reason)) => assert!(reason.contains("683"), "{reason}"),
        other => panic!("a vanished ticket is a failure to count: {other:?}"),
    }
    assert_eq!(fake.submits(), 1, "a fresh unit replaces it");
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Err(NotMeasured::Running(_))),
        "the fresh unit is only waited on: {verdict:?}"
    );
    assert_eq!(fake.submits(), 1);
}

#[tokio::test]
async fn a_ticket_seen_ending_without_measuring_is_forgotten() {
    // Submit, then the wait itself sees the ticket end unmeasured.
    struct EndsAtOnce(Fake);
    impl GateIo for EndsAtOnce {
        async fn stored(&self) -> Result<Option<Stored>, String> {
            self.0.stored().await
        }
        async fn remember(&self, stored: Option<Stored>) -> Result<(), String> {
            self.0.remember(stored).await
        }
        async fn read(&self, id: i64) -> Result<Option<Ticket>, String> {
            self.0.read(id).await
        }
        async fn wait(&self, id: i64, _wait: Duration) -> Result<Option<Ticket>, String> {
            Ok(Some(ticket(id, true, Some("errored"))))
        }
        async fn inherited(&self, ticket: &Ticket) -> Option<String> {
            self.0.inherited(ticket).await
        }
        async fn submit(&self, force: bool) -> Result<i64, String> {
            self.0.submit(force).await
        }
        async fn afresh_head(&self) -> Result<Option<String>, String> {
            self.0.afresh_head().await
        }
        async fn remember_afresh(&self, head: Option<String>) -> Result<(), String> {
            self.0.remember_afresh(head).await
        }
    }
    let fake = EndsAtOnce(Fake::default());
    let verdict = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(verdict, Err(NotMeasured::Failed(_))),
        "{verdict:?}"
    );
    assert_eq!(
        *fake.0.stored.lock().unwrap(),
        None,
        "a failure already reported is not reported again by the next call"
    );
}

#[tokio::test]
async fn a_regate_of_the_same_red_head_measures_again() {
    // After a decision answer or a rescue the head is unchanged: the red already delivered must
    // not be read back from its old ticket.
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert!(matches!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Red { .. })
    ));
    let again = gate_at_head(&fake, "h1", WAIT).await;
    assert!(
        matches!(again, Err(NotMeasured::Running(_))),
        "a fresh unit is only waited on: {again:?}"
    );
    assert_eq!(fake.submits(), 2, "a fresh ticket was requested");
    assert_eq!(
        *fake.forced.lock().unwrap(),
        [false, true],
        "an unforced re-gate would be answered by the red already ended at this fingerprint"
    );
}

/// Gates `h1`, ends its ticket with `ended`, reads it, gates `next`, and answers the `force` of
/// every submission.
async fn forced_after(ended: Ticket, next: &str) -> Vec<bool> {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ended);
    let _ = gate_at_head(&fake, "h1", WAIT).await;
    *fake.stored.lock().unwrap() = None;
    let _ = gate_at_head(&fake, next, WAIT).await;
    fake.forced.lock().unwrap().clone()
}

#[tokio::test]
async fn only_a_regate_of_the_red_head_is_forced() {
    let red = ticket(100, true, Some("failed"));
    assert_eq!(forced_after(red, "h2").await, [false, false]);
    let green = ticket(100, true, Some("passed"));
    assert_eq!(forced_after(green, "h1").await, [false, false]);
}

#[tokio::test]
async fn a_regate_after_a_time_ceiling_hit_is_forced() {
    let mut cut = ticket(100, true, Some("errored"));
    let mut unit = failed_unit("core", None, None);
    unit.status = "errored".to_owned();
    unit.output_tail = Some("out\n[timed out after 1800s]".to_owned());
    cut.units = vec![unit];
    // The call that finds it ended submits the replacement at once.
    assert_eq!(forced_after(cut, "h1").await, [false, true, true]);
    // An end the queue would not replay changes nothing.
    let errored = ticket(100, true, Some("errored"));
    assert_eq!(forced_after(errored, "h1").await, [false, false, false]);
}

#[tokio::test]
async fn the_red_mark_survives_an_unmeasured_forced_run_and_a_green_clears_it() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("failed")));
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_ok());
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(101, true, Some("errored")));
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert_eq!(*fake.forced.lock().unwrap(), [false, true, true]);
    fake.set(ticket(102, true, Some("passed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    assert_eq!(*fake.afresh.lock().unwrap(), None);
}

#[tokio::test]
async fn a_regate_of_a_green_head_still_reads_its_ticket() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    fake.set(ticket(100, true, Some("passed")));
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    assert_eq!(
        gate_at_head(&fake, "h1", WAIT).await,
        Ok(GateVerdict::Green)
    );
    assert_eq!(fake.submits(), 1);
}

#[tokio::test]
async fn a_new_head_gets_its_own_unit() {
    let fake = Fake::default();
    assert!(gate_at_head(&fake, "h1", WAIT).await.is_err());
    assert!(gate_at_head(&fake, "h2", WAIT).await.is_err());
    assert_eq!(fake.submits(), 2);
}

#[test]
fn the_test_step_inherits_only_the_check_ticket_of_the_same_head() {
    let stored = Stored {
        ticket: 3,
        head: "abc".to_owned(),
    };
    assert_eq!(inherit_since(Some(&stored), None, "abc", Some(5)), Some(5));
    assert_eq!(inherit_since(Some(&stored), None, "def", Some(5)), None);
    assert_eq!(inherit_since(Some(&stored), None, "abc", None), None);
    assert_eq!(inherit_since(None, None, "abc", Some(5)), None);
}

#[test]
fn the_test_step_inherits_the_check_queue_time_once_per_head() {
    let stored = Stored {
        ticket: 3,
        head: "abc".to_owned(),
    };
    assert_eq!(
        inherit_since(Some(&stored), Some("abc"), "abc", Some(5)),
        None
    );
    assert_eq!(
        inherit_since(Some(&stored), Some("old"), "abc", Some(5)),
        Some(5)
    );
}
