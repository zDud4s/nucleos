use super::infra_red::{report_section, split};
use super::retry::{InfraRed, infra_red_step};
use std::collections::BTreeMap;

#[test]
fn all_signature_failures_are_infra() {
    let findings = "Failing:\nTIMEOUT [  60.0s] nucleos-core tree_job::a\nthread 'b' panicked at x.rs:1:1:\ncalled `Result::unwrap()` on an `Err` value: PoolTimedOut";
    let split = split(findings);
    assert!(split.is_all_infra(), "{split:?}");
}

#[test]
fn a_panic_on_a_pool_timeout_is_an_infra_red_but_still_replayable() {
    let findings = "thread 'a' panicked at src/lib.rs:1:\npool timed out";
    assert!(super::retry::is_infra_red(findings));
    // The verify replay keeps the stricter rule: a diagnosed red is the branch's own.
    assert!(!super::retry::is_infra_findings(findings));
}

#[test]
fn a_compiler_error_is_never_infra() {
    let findings = "error[E0308]: mismatched types\nos error 32";
    assert!(!split(findings).is_all_infra());
}

#[test]
fn a_mix_is_reported_in_two_lists() {
    let findings = "FAIL [1s] a\nassertion failed: left == right\nTIMEOUT [60s] b";
    let split = split(findings);
    assert!(split.is_mixed(), "{split:?}");
    let section = report_section(findings);
    assert!(section.contains("yours to fix"));
    assert!(section.contains("- TIMEOUT [60s] b"));
    assert!(section.contains("ignore them"));
}

#[test]
fn a_pure_real_red_adds_no_section() {
    assert!(report_section("FAIL [1s] a\nassertion failed").is_empty());
}

#[test]
fn infra_red_retries_twice_then_parks() {
    // Not a capacity wait (`retry::is_capacity_wait`): those are waited out and never capped.
    let findings = "Failing:\nTIMEOUT [60s] a\nFAIL [1s] a: os error 32";
    let mut extra = BTreeMap::new();
    assert_eq!(infra_red_step("b", &mut extra, findings), InfraRed::Retry);
    assert!(extra.contains_key(super::infra_red::SERIAL_RERUN));
    assert_eq!(infra_red_step("b", &mut extra, findings), InfraRed::Retry);
    assert!(matches!(
        infra_red_step("b", &mut extra, findings),
        InfraRed::Park(_)
    ));
}
