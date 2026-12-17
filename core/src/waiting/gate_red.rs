//! Rich `gate_red` payload: failure counts and first failure parsed from the gate output.
//!
//! `GateFailure` is what `tree_job::gate_summary::parse_gate_failure` reads out of a red gate's
//! output and stores on the gate entry; `payload` turns it into the JSON a `gate_red` decision keeps.
//! A figure the output did not state is `None` and its line is left out, never invented.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Choice, Evidence, Link, LinkTarget, ListRow, Mark, Tone};

/// The first failure of a gate log. Every part the log did not give is `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstFailure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// What a red gate's output says about its failing tests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateFailure {
    /// Tests run, summed over the test binaries; `None` without a recognisable summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Tests failed, summed over the test binaries; `None` without a recognisable summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u64>,
    /// Names of the failed tests, in order, without repeats.
    #[serde(default)]
    pub tests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<FirstFailure>,
}

impl GateFailure {
    /// True when the output gave nothing worth storing.
    pub fn is_empty(&self) -> bool {
        self.total.is_none()
            && self.failed.is_none()
            && self.tests.is_empty()
            && self.first.is_none()
    }

    /// "3 of 412 tests failed", or `None` when the counts are not both known.
    pub fn summary(&self) -> Option<String> {
        let (failed, total) = (self.failed?, self.total?);
        Some(format!("{failed} of {total} tests failed"))
    }
}

fn code(text: &str) -> String {
    format!("`{text}`")
}

fn first_row(first: &FirstFailure) -> Option<ListRow> {
    let location = match (&first.file, first.line) {
        (Some(file), Some(line)) => Some(format!("{file}:{line}")),
        (Some(file), None) => Some(file.clone()),
        _ => None,
    };
    let message = first.message.as_deref().filter(|m| !m.is_empty());
    let (text, note) = match (&first.test, location, message) {
        (Some(test), location, message) => (code(test), join_note(location.as_deref(), message)),
        (None, Some(location), message) => (code(&location), message.map(str::to_owned)),
        (None, None, Some(message)) => (message.to_owned(), None),
        (None, None, None) => return None,
    };
    Some(ListRow {
        mark: Some(Mark::Fail),
        text,
        note,
        below: Some(true),
        add: None,
        del: None,
    })
}

fn join_note(location: Option<&str>, message: Option<&str>) -> Option<String> {
    match (location, message) {
        (Some(l), Some(m)) => Some(format!("{} · {m}", code(l))),
        (Some(l), None) => Some(code(l)),
        (None, Some(m)) => Some(m.to_owned()),
        (None, None) => None,
    }
}

/// The JSON a `gate_red` decision stores. `run_id` is the run whose gate failed; without it the
/// payload carries no links.
pub fn payload(failure: &GateFailure, run_id: Option<u64>) -> Value {
    let mut rows: Vec<ListRow> = Vec::new();
    // The first failure's row carries the location and message; the plain list skips its test.
    let first = failure.first.as_ref().and_then(first_row);
    let first_test = failure.first.as_ref().and_then(|f| f.test.as_deref());
    if let Some(row) = first {
        rows.push(row);
    }
    for test in &failure.tests {
        if Some(test.as_str()) == first_test && !rows.is_empty() {
            continue;
        }
        rows.push(ListRow {
            mark: Some(Mark::Fail),
            text: code(test),
            note: None,
            below: None,
            add: None,
            del: None,
        });
    }
    let summary = failure.summary();
    let evidence: Vec<Evidence> = if rows.is_empty() && summary.is_none() {
        Vec::new()
    } else {
        vec![Evidence::List {
            summary: summary.clone(),
            rows,
        }]
    };
    let choices = vec![Choice {
        id: "reopen".to_owned(),
        label: "Re-open leaf".to_owned(),
        past: "Re-opened".to_owned(),
        consequence: "The leaf restarts with the gate's failures as its brief.".to_owned(),
        tone: Tone::Affirm,
        is_proposal: false,
        answer: None,
    }];
    let links: Vec<Link> = run_id
        .map(|id| {
            let route = format!("/runs/{id}");
            let tab = |label: &str, tab: &str| Link {
                label: label.to_owned(),
                target: LinkTarget {
                    route: route.clone(),
                    search: Some(serde_json::Map::from_iter([(
                        "tab".to_owned(),
                        Value::String(tab.to_owned()),
                    )])),
                },
            };
            vec![
                tab("Gate log", "gate"),
                tab("Last steps", "steps"),
                Link {
                    label: format!("Run #{id}"),
                    target: LinkTarget {
                        route: route.clone(),
                        search: None,
                    },
                },
            ]
        })
        .unwrap_or_default();
    let mut payload = json!({
        "type": "gate_red",
        "evidence": evidence,
        "choices": choices,
        "answerable": true,
        "answer_consequence": "Give the leaf a different instruction.",
        "links": links,
    });
    if let (Some(summary), Some(map)) = (summary, payload.as_object_mut()) {
        map.insert("summary".to_owned(), Value::String(summary));
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> GateFailure {
        GateFailure {
            total: Some(412),
            failed: Some(3),
            tests: vec!["a::one".into(), "a::two".into(), "b::three".into()],
            first: Some(FirstFailure {
                test: Some("a::one".into()),
                message: Some("expected Running, got Parked".into()),
                file: Some("split_wait.rs".into()),
                line: Some(214),
            }),
        }
    }

    #[test]
    fn the_payload_carries_counts_tests_first_failure_choice_and_links() {
        let p = payload(&full(), Some(31006));
        assert_eq!(p["type"], "gate_red");
        assert_eq!(p["summary"], "3 of 412 tests failed");
        assert_eq!(p["answerable"], true);
        assert_eq!(p["choices"][0]["label"], "Re-open leaf");
        let rows = p["evidence"][0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0]["note"],
            "`split_wait.rs:214` · expected Running, got Parked"
        );
        assert_eq!(p["links"].as_array().unwrap().len(), 3);
        assert_eq!(p["links"][0]["label"], "Gate log");
        assert_eq!(p["links"][1]["target"]["search"]["tab"], "steps");
    }

    #[test]
    fn nothing_unknown_is_invented() {
        let only_tests = GateFailure {
            tests: vec!["a::one".into()],
            ..GateFailure::default()
        };
        let p = payload(&only_tests, None);
        assert!(p.get("summary").is_none());
        assert_eq!(p["links"].as_array().unwrap().len(), 0);
        assert_eq!(p["evidence"][0]["rows"].as_array().unwrap().len(), 1);
        assert!(p["evidence"][0].get("summary").is_none());
    }
}
