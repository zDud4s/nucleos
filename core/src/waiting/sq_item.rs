//! The builder of a spec question (`sq-*`) item: what the extractor knew about the question
//! (`context`, `options`, `section`, `why_owner`, columns of `spec_questions`) becomes the item's
//! summary, evidence, link and choices. Questions raised before those columns existed have none of
//! them: they show only the link to the spec and an empty summary, never a copy of the title.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::SqlitePool;

use super::build::{
    ANSWER_CONSEQUENCE, FACT_MAX, LINE_MAX, choice, cut, facts, link, link_proposal,
};
use super::item::{Tone, WaitingItem};
use crate::spec_backlog::model::OwnerDecision;

/// The most choices an item shows besides the free-text "Answer…" slot.
const CHOICE_SLOTS: usize = 2;

/// What the extractor stored with one spec question, plus the path of its spec.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SqContext {
    pub context: Option<String>,
    /// `(label, consequence)` of each option, in the order stored.
    pub options: Vec<(String, String)>,
    pub section: Option<String>,
    pub why_owner: Option<String>,
    pub spec_path: Option<String>,
}

/// The options column: a JSON list of `{label, consequence}`; a bare string is a label.
fn parse_options(raw: &str) -> Vec<(String, String)> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            let (label, consequence) = match entry {
                Value::String(label) => (label.as_str(), ""),
                other => (
                    other.get("label").and_then(Value::as_str)?,
                    other
                        .get("consequence")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
            };
            let label = cut(label, LINE_MAX);
            (!label.is_empty()).then(|| (label, cut(consequence, FACT_MAX)))
        })
        .collect()
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The context of every open spec question, by question id. Unreadable gives none: every question
/// is then built as an old one, with the link only.
pub(super) async fn load(pool: &SqlitePool) -> HashMap<String, SqContext> {
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT q.id, q.context, q.options, q.section, q.why_owner, s.path \
         FROM spec_questions q LEFT JOIN specs s ON s.id = q.spec_id WHERE q.status = 'open'",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "reading spec question context failed");
        Vec::new()
    });
    rows.into_iter()
        .map(|(id, context, options, section, why_owner, spec_path)| {
            let context = SqContext {
                context: non_empty(context),
                options: options.as_deref().map(parse_options).unwrap_or_default(),
                section: non_empty(section),
                why_owner: non_empty(why_owner),
                spec_path: non_empty(spec_path),
            };
            (id, context)
        })
        .collect()
}

/// The first sentence of `text`: up to the first sentence end or line break.
fn first_sentence(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len();
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let next = chars.peek().map(|(_, next)| *next);
        if ch == '\n' || (matches!(ch, '.' | '?' | '!') && next.is_none_or(char::is_whitespace)) {
            end = at + ch.len_utf8();
            break;
        }
    }
    cut(&text[..end], LINE_MAX)
}

/// Builds the item of spec question `decision` on top of its fallback `item`.
pub(super) fn apply(item: &mut WaitingItem, decision: &OwnerDecision, ctx: &SqContext) {
    item.title = cut(&decision.question, LINE_MAX);
    item.question = item.title.clone();
    item.summary = ctx
        .context
        .as_deref()
        .map(first_sentence)
        .unwrap_or_default();
    item.evidence = facts(vec![
        (
            "Context",
            cut(ctx.context.as_deref().unwrap_or_default(), FACT_MAX),
        ),
        (
            "Why you",
            cut(ctx.why_owner.as_deref().unwrap_or_default(), FACT_MAX),
        ),
    ]);

    if let Some(path) = ctx.spec_path.as_deref() {
        let mut search = vec![("path", Value::from(path))];
        let label = match ctx.section.as_deref() {
            Some(section) => {
                search.push(("section", Value::from(section)));
                format!("Spec \u{a7}{}", cut(section, 80))
            }
            None => "Spec".to_owned(),
        };
        item.links.push(link(&label, "/specs", &search));
    }

    if ctx.options.is_empty() || !item.answerable {
        return;
    }
    let proposed = decision
        .triage
        .proposed_answer
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let mut options: Vec<(usize, &(String, String))> = ctx.options.iter().enumerate().collect();
    // The proposed option first, so it never falls into the "Answer…" slot.
    options.sort_by_key(|(index, (label, _))| {
        (
            !proposed.is_some_and(|text| text.eq_ignore_ascii_case(label)),
            *index,
        )
    });
    item.choices = options
        .into_iter()
        .take(CHOICE_SLOTS)
        .map(|(index, (label, consequence))| {
            let consequence = if consequence.is_empty() {
                ANSWER_CONSEQUENCE
            } else {
                consequence.as_str()
            };
            let mut one = choice(
                &format!("opt-{}", index + 1),
                label,
                label,
                consequence,
                Tone::Neutral,
            );
            one.answer = Some(label.clone());
            one
        })
        .collect();
    item.proposal = proposed.and_then(|text| {
        link_proposal(
            &mut item.choices,
            text,
            decision.triage.citation.as_deref(),
            None,
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::TriageMeta;
    use crate::waiting::build::{Projects, fallback_item};
    use crate::waiting::item::Evidence;

    fn question(proposed: Option<&str>) -> OwnerDecision {
        OwnerDecision {
            origin: "spec_question".to_owned(),
            id: "sq-1".to_owned(),
            subject: "spec-9".to_owned(),
            subject_title: Some("design".to_owned()),
            question: "Is the cap 10 or 20?".to_owned(),
            answer: None,
            status: "open".to_owned(),
            created_at: "2026-12-17T08:00:00Z".to_owned(),
            answered_at: None,
            kind: "decision".to_owned(),
            tree_id: None,
            node_id: None,
            at: "2026-12-17T08:00:00Z".to_owned(),
            obsolete_reason: None,
            triage: TriageMeta {
                proposed_answer: proposed.map(str::to_owned),
                ..TriageMeta::default()
            },
        }
    }

    fn built(decision: &OwnerDecision, ctx: &SqContext) -> WaitingItem {
        let mut item = fallback_item(decision, &Projects::default());
        apply(&mut item, decision, ctx);
        assert!(item.choices.len() <= CHOICE_SLOTS);
        if let Some(proposal) = &item.proposal {
            assert!(item.choices.iter().any(|c| c.id == proposal.choice_id));
        }
        item
    }

    fn option(label: &str) -> (String, String) {
        (label.to_owned(), format!("{label} happens."))
    }

    #[test]
    fn context_gives_evidence_and_a_summary_that_is_not_the_title() {
        let ctx = SqContext {
            context: Some("The spec caps retries. It does not say at what number.".to_owned()),
            why_owner: Some("Only you set the budget.".to_owned()),
            section: Some("4 Limits".to_owned()),
            spec_path: Some("specs/design.md".to_owned()),
            ..SqContext::default()
        };
        let item = built(&question(None), &ctx);
        assert_eq!(item.summary, "The spec caps retries.");
        assert_ne!(item.summary, item.title);
        let Some(Evidence::Facts { rows }) = item.evidence.first() else {
            panic!("no facts");
        };
        let keys: Vec<&str> = rows.iter().map(|row| row.k.as_str()).collect();
        assert_eq!(keys, ["Context", "Why you"]);
        assert_eq!(item.links.len(), 1);
        assert_eq!(item.links[0].label, "Spec \u{a7}4 Limits");
    }

    #[test]
    fn no_context_gives_only_the_link_and_an_empty_summary() {
        let ctx = SqContext {
            spec_path: Some("specs/design.md".to_owned()),
            ..SqContext::default()
        };
        let item = built(&question(None), &ctx);
        assert!(item.summary.is_empty());
        assert!(item.evidence.is_empty());
        assert_eq!(item.links.len(), 1);
        assert_eq!(item.links[0].label, "Spec");
    }

    #[test]
    fn three_options_respect_the_slots_with_the_proposed_first() {
        let ctx = SqContext {
            options: vec![option("Ten"), option("Twenty"), option("Fifty")],
            ..SqContext::default()
        };
        let item = built(&question(Some("fifty")), &ctx);
        assert_eq!(item.choices.len(), 2);
        assert_eq!(item.choices[0].label, "Fifty");
        assert!(item.choices[0].is_proposal);
        assert_eq!(item.choices[0].consequence, "Fifty happens.");
        assert_eq!(item.choices[1].label, "Ten");
        assert!(item.choices.iter().all(|c| c.label != "Twenty"));
    }

    #[test]
    fn a_proposed_answer_without_options_keeps_the_accept_choice() {
        let item = built(&question(Some("Ten")), &SqContext::default());
        assert_eq!(item.choices.len(), 1);
        assert_eq!(item.choices[0].id, "accept");
    }

    #[test]
    fn options_parse_from_objects_and_strings() {
        let parsed = parse_options(r#"[{"label":"A","consequence":"x"},"B",{"nope":1}]"#);
        assert_eq!(
            parsed,
            vec![
                ("A".to_owned(), "x".to_owned()),
                ("B".to_owned(), String::new())
            ]
        );
        assert!(parse_options("not json").is_empty());
    }
}
