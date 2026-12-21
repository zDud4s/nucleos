//! Whether a post-merge gate unit was killed by the stall watch, read from its stored tail.

/// Whether a unit's stored tail says the stall watch killed it. The verify executor writes
/// `stalled: <reason>` at both ends of the tail and the row keeps the last characters, so the last
/// non-empty line is the one to read. A gate-anomaly stop (`gate stopped: ...`) is not a stall.
pub(super) fn was_stalled(tail: Option<&str>) -> bool {
    tail.and_then(|t| t.lines().rev().find(|l| !l.trim().is_empty()))
        .is_some_and(|line| line.starts_with("stalled: "))
}

/// At least one tail, and every one says the stall watch killed its unit: the gate measured
/// nothing about the code.
pub(super) fn all_stalled<'a>(tails: impl IntoIterator<Item = Option<&'a str>>) -> bool {
    let mut any = false;
    tails.into_iter().all(|t| {
        any = true;
        was_stalled(t)
    }) && any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn was_stalled_reads_the_last_line_only() {
        let stalled = "stalled: ran past the hard ceiling of 60 min\nx\n\
                       stalled: ran past the hard ceiling of 60 min\n";
        assert!(was_stalled(Some(stalled)));
        assert!(!was_stalled(None));
        assert!(!all_stalled(std::iter::empty()));
        assert!(all_stalled([Some(stalled), Some(stalled)]));
        assert!(!all_stalled([Some(stalled), Some("timeout")]));
        assert!(!was_stalled(Some("")));
        assert!(!was_stalled(Some("timeout")));
        assert!(!was_stalled(Some("gate stopped: ratio")));
        assert!(!was_stalled(Some(
            "stalled: no output\nFAIL some::test\nerror: test run failed"
        )));
    }
}
