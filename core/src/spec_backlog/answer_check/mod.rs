//! Answer check: decides whether a spec question is already answered, verbatim, by the spec text
//! (rule 2) or by the spec plus answered decisions (rule 4). See the auto-close design spec.
//!
//! The model proposes, code disposes: a verdict closes only when `decide` finds the quote literally
//! in a source. Every failure (no overlap, cap spent, model error, bad JSON) is `Leave`.
//!
//! Wiring (rules 2 and 4) calls `check_question` and acts on `Checked::decision` only when
//! `Settings::is_live()`; in shadow mode it logs `Checked` and changes nothing.

mod decide;
mod request;
mod sections;
mod settings;

#[cfg(test)]
mod eval_tests;

pub use decide::{
    Decision, MIN_QUOTE_CHARS, Source, decide, quote_not_found, quote_section, section_hash,
    verify_quote,
};
pub use request::{
    ClassifierRequest, Confidence, DecisionText, Kind, MODEL, Verdict, build_request, parse_reply,
    reply_schema,
};
pub use sections::{Section, select_sections, spec_title, split_sections};
pub use settings::{CallBudget, Mode, PER_SPEC_CAP, Settings};

/// The one model call. The host implements it with the daemon's model plumbing; errors are text.
#[async_trait::async_trait]
pub trait Classifier: Send + Sync {
    async fn classify(&self, request: &ClassifierRequest) -> Result<String, String>;
}

/// Everything a pass needs to act on or log one question.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub decision: Decision,
    /// The parsed verdict, `None` when no model call was made or the call failed.
    pub verdict: Option<Verdict>,
    pub called: bool,
    /// A high-confidence verdict cited text no source holds (§8 metric).
    pub quote_not_found: bool,
    /// The daily cap was spent: the pass should stop.
    pub budget_spent: bool,
}

impl Checked {
    fn leave() -> Self {
        Self {
            decision: Decision::Leave,
            verdict: None,
            called: false,
            quote_not_found: false,
            budget_spent: false,
        }
    }
}

/// Classifies one question. `spec_location` labels the spec in the outcome; `decisions` are the
/// answered decisions of rule 4 (empty for rule 2, at most 5 by the caller). `day` keys the daily
/// budget.
#[allow(clippy::too_many_arguments)]
pub async fn check_question(
    classifier: &dyn Classifier,
    budget: &mut CallBudget,
    settings: &Settings,
    day: &str,
    question_id: &str,
    question: &str,
    spec_location: &str,
    spec_text: &str,
    decisions: &[DecisionText],
) -> Checked {
    let chosen = select_sections(question, spec_text);
    if chosen.is_empty() && decisions.is_empty() {
        return Checked::leave();
    }
    if !budget.try_take(day, settings.daily_call_cap) {
        return Checked {
            budget_spent: true,
            ..Checked::leave()
        };
    }
    let req = build_request(
        question_id,
        question,
        &spec_title(spec_text),
        &chosen,
        decisions,
    );
    let Ok(reply) = classifier.classify(&req).await else {
        return Checked {
            called: true,
            ..Checked::leave()
        };
    };
    let verdict = parse_reply(&reply);
    let mut sources = vec![Source {
        location: spec_location,
        text: spec_text,
    }];
    sources.extend(decisions.iter().map(|d| Source {
        location: &d.id,
        text: &d.text,
    }));
    Checked {
        decision: decide(&verdict, &sources),
        quote_not_found: quote_not_found(&verdict, &sources),
        verdict: Some(verdict),
        called: true,
        budget_spent: false,
    }
}
