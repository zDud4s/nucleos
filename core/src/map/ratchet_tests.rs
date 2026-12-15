//! Two ratchets over the núcleo's own sources: every write of an entity's `status` sits beside the
//! call that records the transition, and no entity gains a state its diagram does not draw.
//!
//! Everything is inside `mod checks` behind `cfg(test)`, so the extractor, which stops reading a file
//! at its test module, never takes the sample statements below for production writes.

#[cfg(test)]
mod checks {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::super::{KNOWN_STATES, drawn, machines, transitions};

    /// Lines above and below a write within which its `record` call must appear.
    const BEFORE: usize = 12;
    const AFTER: usize = 30;

    /// What counts as recording: the helper itself and the wrappers that call it.
    const RECORDERS: [&str; 5] = [
        "transition::record(",
        "record_on(",
        "record_query(",
        "record_unfinished(",
        "record_expiries(",
    ];

    /// Files whose writes are not recorded yet, each with why. A new entry needs a reason a reader
    /// would accept: "it was easier" is not one.
    const ALLOWED: [(&str, &str); 0] = [];

    fn repository() -> PathBuf {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(std::env::current_dir().unwrap(), directory);
        directory.ancestors().nth(3).unwrap().to_path_buf()
    }

    /// Production Rust files, as paths relative to `root` with `/` separators.
    fn sources(root: &Path, directory: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "tests" {
                    sources(root, &path, found);
                }
            } else if name.ends_with(".rs")
                && name != "tests.rs"
                && !name.starts_with("tests_")
                && !name.ends_with("_tests.rs")
            {
                let relative = path.strip_prefix(root).unwrap();
                found.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }

    fn is_entity(table: &str, column: &str) -> bool {
        column == "status" && KNOWN_STATES.iter().any(|(known, _)| *known == table)
    }

    /// The lines of the entity writes in `source` that have no recorder beside them.
    fn unrecorded(path: &str, source: &str) -> Vec<usize> {
        let lines: Vec<&str> = source.lines().collect();
        let mut missing: Vec<usize> = transitions(path, source)
            .into_iter()
            .filter(|(table, column, _)| is_entity(table, column))
            .map(|(_, _, transition)| transition.line)
            .filter(|line| {
                let from = line.saturating_sub(BEFORE + 1);
                let to = (line + AFTER).min(lines.len());
                !lines[from..to]
                    .iter()
                    .filter(|text| !text.trim_start().starts_with("//"))
                    .any(|text| RECORDERS.iter().any(|call| text.contains(call)))
            })
            .collect();
        missing.dedup();
        missing
    }

    #[test]
    fn every_status_write_records_its_transition() {
        let root = repository();
        let mut files = Vec::new();
        sources(&root, &root.join("core/src"), &mut files);

        let mut missing = Vec::new();
        for path in &files {
            if ALLOWED.iter().any(|(allowed, _)| allowed == path) {
                continue;
            }
            let source = fs::read_to_string(root.join(path)).unwrap();
            for line in unrecorded(path, &source) {
                missing.push(format!("{path}:{line}"));
            }
        }

        assert!(
            missing.is_empty(),
            "these writes change a status without `transition::record` beside them: {missing:#?}"
        );
        for (path, why) in ALLOWED {
            assert!(
                files.iter().any(|file| file == path),
                "{path} is gone: {why}"
            );
        }
    }

    #[test]
    fn the_ratchet_sees_a_write_nothing_records() {
        let bare = "async fn f() {\n    q(\"UPDATE specs SET status = 'done' WHERE id = ?\");\n}\n";
        let recorded = "async fn f() {\n    q(\"UPDATE specs SET status = 'done' WHERE id = ?\");\n    \
                        record_on(pool);\n}\n";
        let commented = "async fn f() {\n    q(\"UPDATE specs SET status = 'done' WHERE id = ?\");\n    \
                         // record_on(pool);\n}\n";

        assert_eq!(unrecorded("core/src/x.rs", bare), vec![2]);
        assert!(unrecorded("core/src/x.rs", recorded).is_empty());
        assert_eq!(unrecorded("core/src/x.rs", commented), vec![2]);
    }

    #[test]
    fn no_entity_has_a_state_its_diagram_does_not_draw() {
        let states = machines(&repository()).unwrap();

        let stale: Vec<_> = states
            .machines
            .iter()
            .filter(|machine| machine.stale)
            .map(|machine| (&machine.table, &machine.states))
            .collect();
        assert!(
            stale.is_empty(),
            "add these states to the diagram: {stale:#?}"
        );
        for (table, _) in KNOWN_STATES {
            assert!(
                states
                    .machines
                    .iter()
                    .any(|machine| machine.table == table && machine.column == "status"),
                "the extractor no longer draws {table}"
            );
        }
    }

    /// The extractor reads SQL literals only; a state that is always bound reaches it as `?`. These
    /// two vocabularies are declared in one place each, so they are read from there.
    #[test]
    fn every_declared_verify_and_spec_status_is_drawn() {
        let root = repository();
        let quoted = |line: &str| line.split('"').nth(1).map(str::to_string);

        let runs = fs::read_to_string(root.join("core/src/verify/runs.rs")).unwrap();
        let verify: Vec<String> = runs
            .lines()
            .filter(|line| line.starts_with("pub const STATUS_"))
            .filter_map(quoted)
            .collect();
        let model = fs::read_to_string(root.join("core/src/spec_backlog/model.rs")).unwrap();
        let spec: Vec<String> = model
            .lines()
            .skip_while(|line| line.trim() != "SpecStatus {")
            .skip(1)
            .take_while(|line| line.trim() != "}")
            .filter_map(quoted)
            .collect();

        for (table, declared) in [("verify_runs", verify), ("specs", spec)] {
            assert!(!declared.is_empty(), "no vocabulary found for {table}");
            for state in declared {
                assert!(drawn(table, "status", &state), "{table} gained `{state}`");
            }
        }
    }

    #[test]
    fn a_state_nothing_draws_marks_only_that_machine() {
        assert!(!drawn("specs", "status", "teleported"));
        assert!(drawn("specs", "status", "done"));
        assert!(drawn("specs", "status", "?"));
        assert!(drawn("some_other_table", "status", "teleported"));
    }
}
