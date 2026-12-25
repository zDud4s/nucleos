use super::*;

macro_rules! fixture {
    ($case:literal) => {
        (
            include_str!(concat!("fixtures/", $case, "/base.yaml")),
            include_str!(concat!("fixtures/", $case, "/ours.yaml")),
            include_str!(concat!("fixtures/", $case, "/theirs.yaml")),
        )
    };
}

fn run(case: (&str, &str, &str)) -> Verdict {
    classify(case.0, case.1, case.2)
}

fn reasons(verdict: Verdict) -> Vec<Reason> {
    match verdict {
        Verdict::NeedsOwner { reasons } => reasons,
        other => panic!("expected NeedsOwner, got {other:?}"),
    }
}

fn labels(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.label.as_str()).collect()
}

fn group_names(merged: &str) -> Vec<String> {
    let value: Value = serde_yaml::from_str(merged).unwrap();
    value["tests"]["groups"]
        .as_mapping()
        .unwrap()
        .keys()
        .map(|key| key.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn case_1094_keeps_both_sides_in_stable_order() {
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        comments_dropped,
    } = run(fixture!("case_1094"))
    else {
        panic!("expected AdditionOnly");
    };
    assert_eq!(labels(&from_ours), ["push_gates"]);
    assert_eq!(
        labels(&from_theirs),
        [
            "devtime-bench",
            "gate-threads",
            "heavy_disk_io",
            "pwa_icons"
        ]
    );
    assert_eq!(
        group_names(&merged),
        [
            "core",
            "sidecars",
            "shell",
            "tauri",
            "push_gates",
            "devtime-bench",
            "gate-threads",
            "heavy_disk_io",
            "pwa_icons"
        ]
    );
    assert!(comments_dropped);
    assert!(!merged.contains("<<<<<<<"));
}

#[test]
fn removed_group_needs_owner() {
    let found = reasons(run(fixture!("removed_group")));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, ReasonKind::Removed);
    assert_eq!(found[0].path, "beta");
}

#[test]
fn removed_path_needs_owner() {
    let found = reasons(run(fixture!("removed_path")));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, ReasonKind::Removed);
    assert_eq!(found[0].line(), "alpha.paths: \"b/\" -> <absent>");
}

#[test]
fn changed_command_needs_owner_even_from_one_side() {
    let found = reasons(run(fixture!("changed_command")));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, ReasonKind::Changed);
    assert_eq!(
        found[0].line(),
        "alpha.command: \"run alpha\" -> \"run alpha --fast\""
    );
}

#[test]
fn same_key_different_content_is_a_collision() {
    let found = reasons(run(fixture!("same_key_different_content")));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, ReasonKind::KeyCollision);
    assert_eq!(found[0].path, "x");
}

#[test]
fn same_key_same_content_counts_once() {
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        ..
    } = run(fixture!("same_key_same_content"))
    else {
        panic!("expected AdditionOnly");
    };
    assert_eq!(group_names(&merged), ["alpha", "x"]);
    assert_eq!(labels(&from_ours), ["x"]);
    assert!(from_theirs.is_empty());
}

#[test]
fn comment_only_difference_drops_comments() {
    let case = fixture!("comment_only");
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        comments_dropped,
    } = run(case)
    else {
        panic!("expected AdditionOnly");
    };
    assert!(comments_dropped);
    assert!(from_ours.is_empty() && from_theirs.is_empty());
    let parsed = |text: &str| serde_yaml::from_str::<Value>(text).unwrap();
    assert_eq!(parsed(&merged), parsed(case.2));
}

#[test]
fn unparseable_side_needs_owner() {
    let found = reasons(run(fixture!("unparseable")));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, ReasonKind::Unparseable);
    assert_eq!(found[0].path, "theirs");
}

#[test]
fn classify_is_idempotent_and_side_symmetric() {
    let (base, ours, theirs) = fixture!("case_1094");
    let Verdict::AdditionOnly { merged, .. } = classify(base, ours, theirs) else {
        panic!("expected AdditionOnly");
    };
    let Verdict::AdditionOnly { merged: again, .. } = classify(base, &merged, &merged) else {
        panic!("expected AdditionOnly");
    };
    assert_eq!(again, merged);
    let Verdict::AdditionOnly {
        merged: swapped, ..
    } = classify(base, theirs, ours)
    else {
        panic!("expected AdditionOnly");
    };
    let mut forward = group_names(&merged);
    let mut backward = group_names(&swapped);
    assert_ne!(forward, backward, "the order follows the side order");
    forward.sort();
    backward.sort();
    assert_eq!(forward, backward);
    let parsed = |text: &str| serde_yaml::from_str::<Value>(text).unwrap();
    assert_eq!(parsed(&merged), parsed(&swapped));
}

#[test]
fn empty_base_counts_everything_as_added() {
    let (_, ours, theirs) = fixture!("same_key_same_content");
    assert!(matches!(
        classify("", ours, theirs),
        Verdict::AdditionOnly { .. }
    ));
}

#[test]
fn unverified_addition_fails_on_a_missing_path() {
    let verdict = run(fixture!("unverified_addition"));
    assert!(matches!(verdict, Verdict::AdditionOnly { .. }));
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("present.py"), "").unwrap();
    let failed = verify_additions(&verdict, root.path()).unwrap_err();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].kind, ReasonKind::UnverifiedAddition);
    assert_eq!(failed[0].path, "x.paths");
    assert!(failed[0].diff.contains("missing/file.py"));
    std::fs::create_dir(root.path().join("missing")).unwrap();
    std::fs::write(root.path().join("missing/file.py"), "").unwrap();
    assert!(verify_additions(&verdict, root.path()).is_ok());
}

#[test]
fn verify_accepts_globs_by_their_literal_directory() {
    let base = "tests:\n  groups:\n    a:\n      paths: [a/]\n      command: run a\n";
    let theirs = "tests:\n  groups:\n    a:\n      paths: [a/]\n      command: run a\n    g:\n      paths: ['sub/dir/**']\n      command: run g\n";
    let verdict = classify(base, base, theirs);
    let root = tempfile::tempdir().unwrap();
    assert!(verify_additions(&verdict, root.path()).is_err());
    std::fs::create_dir(root.path().join("sub")).unwrap();
    std::fs::create_dir(root.path().join("sub/dir")).unwrap();
    assert!(verify_additions(&verdict, root.path()).is_ok());
}

#[test]
fn new_group_without_command_is_unverified() {
    let base = "tests:\n  groups:\n    a:\n      paths: [a/]\n      command: run a\n";
    let theirs = format!("{base}    g:\n      paths: []\n");
    let verdict = classify(base, base, &theirs);
    let root = tempfile::tempdir().unwrap();
    let failed = verify_additions(&verdict, root.path()).unwrap_err();
    assert_eq!(failed[0].path, "g.command");
}

#[test]
fn list_entry_additions_from_both_sides_are_unioned() {
    let base = "tests:\n  groups:\n    a:\n      paths: [a/]\n      command: run a\n";
    let ours = base.replace("[a/]", "[a/, b/]");
    let theirs = base.replace("[a/]", "[a/, c/]");
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        ..
    } = classify(base, &ours, &theirs)
    else {
        panic!("expected AdditionOnly");
    };
    assert_eq!(labels(&from_ours), ["a.paths+b/"]);
    assert_eq!(labels(&from_theirs), ["a.paths+c/"]);
    let value: Value = serde_yaml::from_str(&merged).unwrap();
    let paths: Vec<&str> = value["tests"]["groups"]["a"]["paths"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(paths, ["a/", "b/", "c/"]);
}

#[test]
fn audit_summary_lists_both_sides() {
    let Verdict::AdditionOnly {
        from_ours,
        from_theirs,
        ..
    } = run(fixture!("case_1094"))
    else {
        panic!("expected AdditionOnly");
    };
    assert_eq!(
        audit_summary(&[("master", &from_theirs), ("branch", &from_ours)]),
        "auto-resolved: +devtime-bench, +gate-threads, +heavy_disk_io, +pwa_icons (master); +push_gates (branch)"
    );
    let verdict = run(fixture!("case_1094"));
    assert_eq!(
        verdict.audit_summary("branch", "master").unwrap(),
        "auto-resolved: +devtime-bench, +gate-threads, +heavy_disk_io, +pwa_icons (master); +push_gates (branch)"
    );
    assert_eq!(
        audit_summary(&[("master", &[]), ("branch", &from_ours)]),
        "auto-resolved: +push_gates (branch)"
    );
}

#[test]
fn owner_diff_has_one_line_per_reason() {
    let found = reasons(run(fixture!("changed_command")));
    let text = owner_diff(&found);
    assert_eq!(text.lines().count(), found.len());
    assert!(text.starts_with("alpha.command: "));
    assert!(run(fixture!("case_1094")).audit_summary("a", "b").is_some());
}
