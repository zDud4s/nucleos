//! Precision eval over the hand-labelled resource-manager questions (§8), with stubbed classifiers:
//! no live model call. The label file lives outside the repo, so the full-set test skips when it is
//! absent and an embedded sample always runs.

use super::*;

const SAMPLE: &str = "\
| id | question | class | evidence | decided value |
|---|---|---|---|---|
| 929d0ed4 | Has the owner approved the spec? | ANSWERED | Header line 4 | approved |
| cf6b7493 | OD-R3 relocate CARGO_HOME (dup of a4818ab3) | ANSWERED | 0.1 OD-R3 | No relocation; observed site; opt-in per project |
| 5bdceb80 | OD-R7 share attribution informational only | ANSWERED | 0.1 OD-R7 | informational only |
| 153e929d | How to register MCP tools in route_index | UNSURE | 14.2 | implementer verifies |
| ca3cb878 | 30-day measurement: who runs it, is spec done before | OPEN | Section 22 | - |
| 7c0440ad | Does daemon log rotation exist? 14 d / 500 MB | SUPERSEDED | Landed F0 | existing rotation kept |
| 05a0ad1e | run_floor_gb (5) vs disk.floor_gb (15) | UNSURE | 8.1 | partly superseded by D12 |
| a60b2576 | 'X GB' warning for user-global tool caches | OPEN | 7.4 | - |
";

const LABEL_FILE: &str = "C:/nucleos-dev/scratch/resource-manager-questions-triage-2026-12-17.md";

#[derive(Debug, Clone, PartialEq)]
struct Label {
    id: String,
    question: String,
    class: String,
    value: String,
}

fn parse_labels(md: &str) -> Vec<Label> {
    md.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split('|').map(str::trim).collect();
            let id = cols.get(1)?;
            (id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit())).then(|| Label {
                id: id.to_string(),
                question: cols[2].to_string(),
                class: cols[3].to_string(),
                // Last cell: an evidence cell may itself contain a `|`.
                value: cols[cols.len() - 2].to_string(),
            })
        })
        .collect()
}

/// The decisive sentence a correct stub quotes; the synthetic spec holds it under the question.
fn sentence(l: &Label) -> String {
    format!("The decision recorded for this question is: {}.", l.value)
}

fn spec_for(labels: &[Label]) -> String {
    let mut s = String::from("# Resource manager\n\n");
    for l in labels {
        let body = match l.class.as_str() {
            "ANSWERED" | "SUPERSEDED" => sentence(l),
            _ => "The spec leaves this point undecided.".to_string(),
        };
        s.push_str(&format!("## {}\n{}\n{}\n\n", l.id, l.question, body));
    }
    s
}

#[derive(Clone, Copy)]
enum Stub {
    /// Answers each label with its own class and the right quote.
    Faithful,
    /// Claims ANSWERED/high for everything, quoting text the spec does not hold.
    Fabricating,
    /// Claims ANSWERED/high quoting a real sentence of another section.
    WrongSection,
}

struct StubClassifier<'a> {
    labels: &'a [Label],
    kind: Stub,
}

fn reply(verdict: &str, quote: Option<String>, value: &str, conf: &str) -> String {
    serde_json::json!({
        "verdict": verdict, "quote": quote, "value": value, "section": null, "confidence": conf
    })
    .to_string()
}

#[async_trait::async_trait]
impl Classifier for StubClassifier<'_> {
    async fn classify(&self, req: &ClassifierRequest) -> Result<String, String> {
        let at = req.prompt.find("Question (").ok_or("no question")?;
        let id = &req.prompt[at + 10..at + 18];
        let me = self
            .labels
            .iter()
            .find(|l| l.id == id)
            .ok_or("unknown id")?;
        Ok(match self.kind {
            Stub::Faithful => match me.class.as_str() {
                "ANSWERED" => reply("ANSWERED", Some(sentence(me)), &me.value, "high"),
                "SUPERSEDED" => reply("SUPERSEDED", Some(sentence(me)), &me.value, "high"),
                "OPEN" => reply("OPEN", None, "", "high"),
                _ => reply("UNSURE", None, "", "low"),
            },
            Stub::Fabricating => reply(
                "ANSWERED",
                Some("an invented sentence the spec never contained".into()),
                "invented",
                "high",
            ),
            Stub::WrongSection => {
                let other = self
                    .labels
                    .iter()
                    .find(|l| l.id != id && l.class == "ANSWERED")
                    .ok_or("no other")?;
                reply("ANSWERED", Some(sentence(other)), &other.value, "high")
            }
        })
    }
}

#[derive(Debug, Default, PartialEq)]
struct Report {
    false_closures: usize,
    closed_correct: usize,
    proposed: usize,
    quote_not_found: usize,
    calls: usize,
    answered_or_superseded: usize,
}

async fn run(labels: &[Label], kind: Stub) -> Report {
    let spec = spec_for(labels);
    let stub = StubClassifier { labels, kind };
    let settings = Settings::default();
    let mut budget = CallBudget::default();
    let mut r = Report::default();
    for l in labels {
        if matches!(l.class.as_str(), "ANSWERED" | "SUPERSEDED") {
            r.answered_or_superseded += 1;
        }
        let c = check_question(
            &stub,
            &mut budget,
            &settings,
            "d",
            &l.id,
            &l.question,
            "spec.md",
            &spec,
            &[],
        )
        .await;
        r.calls += usize::from(c.called);
        r.quote_not_found += usize::from(c.quote_not_found);
        match c.decision {
            Decision::Close { value, .. } => {
                if l.class == "ANSWERED" && value == l.value {
                    r.closed_correct += 1;
                } else {
                    r.false_closures += 1;
                }
            }
            Decision::Propose { .. } => r.proposed += 1,
            Decision::Leave => {}
        }
    }
    r
}

/// Lexical baseline: overlap alone can only decide whether to call the model; it never closes.
fn lexical_would_call(labels: &[Label]) -> usize {
    let spec = spec_for(labels);
    labels
        .iter()
        .filter(|l| !select_sections(&l.question, &spec).is_empty())
        .count()
}

fn all_labels() -> Option<Vec<Label>> {
    std::fs::read_to_string(LABEL_FILE)
        .ok()
        .map(|md| parse_labels(&md))
}

#[tokio::test]
async fn faithful_stub_has_no_false_closures_on_the_sample() {
    let labels = parse_labels(SAMPLE);
    assert_eq!(labels.len(), 8);
    let r = run(&labels, Stub::Faithful).await;
    assert_eq!(r.false_closures, 0);
    assert_eq!(r.closed_correct, 3);
    assert_eq!(r.proposed, 1, "SUPERSEDED proposes and never closes");
}

#[tokio::test]
async fn fabricated_quotes_are_blocked_by_the_gate() {
    let labels = parse_labels(SAMPLE);
    let r = run(&labels, Stub::Fabricating).await;
    assert_eq!(r.false_closures, 0);
    assert_eq!(r.closed_correct, 0);
    assert_eq!(r.quote_not_found, r.calls);
}

#[tokio::test]
async fn a_real_but_wrong_quote_is_what_the_harness_must_catch() {
    let labels = parse_labels(SAMPLE);
    let r = run(&labels, Stub::WrongSection).await;
    // The gate cannot see this; the eval can. It is why shadow mode runs first.
    assert!(r.false_closures > 0);
}

#[test]
fn lexical_baseline_never_closes_and_skips_no_overlap() {
    let labels = parse_labels(SAMPLE);
    // Every sample question shares its own text with the synthetic spec.
    assert_eq!(lexical_would_call(&labels), labels.len());
    assert_eq!(
        select_sections("zebra giraffe habitat", &spec_for(&labels)).len(),
        0
    );
}

#[tokio::test]
async fn full_label_set_has_zero_false_closures() {
    let Some(labels) = all_labels() else { return };
    assert_eq!(labels.len(), 49);
    let count = |c: &str| labels.iter().filter(|l| l.class == c).count();
    assert_eq!(
        (count("ANSWERED"), count("SUPERSEDED"), count("OPEN")),
        (28, 4, 4)
    );
    let r = run(&labels, Stub::Faithful).await;
    assert_eq!(r.false_closures, 0);
    assert_eq!(r.closed_correct, 28);
    assert_eq!(r.proposed, 4);
    let fab = run(&labels, Stub::Fabricating).await;
    assert_eq!(fab.false_closures, 0);
    assert!(lexical_would_call(&labels) <= labels.len());
}
