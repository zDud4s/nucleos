//! The decision builder: a stored Waiting payload laid over a decision's fallback item.
//!
//! `decision_item_with` follows the order stored payload, template recogniser, fallback; the
//! fallback itself and the shared helpers stay in `item_build.rs`.

use serde_json::Value;

use super::build::{ANSWER_CONSEQUENCE, Projects, fallback_item, link_proposal};
use super::item::{Choice, Evidence, Impact, ItemType, Link, WaitingItem};
use crate::spec_backlog::model::OwnerDecision;

/// A decision no template recognises (§S4.6): its first line is the question, the rest is
/// "Details", the triage's proposed answer (if any) is the single `Accept` choice, and a notice
/// is informational with no choices.
pub fn decision_item(decision: &OwnerDecision, projects: &Projects) -> WaitingItem {
    decision_item_with(decision, projects, None, None)
}

/// Lays a Waiting payload (§S4.4) over `item`. All or nothing: a payload that is not an object, or
/// whose `type`, `evidence`, `choices`, `impact` or `links` do not parse, changes nothing and gives
/// `false`. Identity, timestamps, node and group stay the row's own. A choice's `answer` is not
/// stored, so it is restored by `templates::restore_answers`.
fn apply_payload(item: &mut WaitingItem, value: &Value) -> bool {
    fn part<T: serde::de::DeserializeOwned>(value: &Value, key: &str) -> Result<Option<T>, ()> {
        match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(raw) => serde_json::from_value(raw.clone())
                .map(Some)
                .map_err(|_| ()),
        }
    }
    fn parts(item: &mut WaitingItem, value: &Value) -> Result<(), ()> {
        if !value.is_object() {
            return Err(());
        }
        let item_type: Option<ItemType> = part(value, "type")?;
        let impact: Option<Impact> = part(value, "impact")?;
        let evidence: Option<Vec<Evidence>> = part(value, "evidence")?;
        let choices: Option<Vec<Choice>> = part(value, "choices")?;
        let links: Option<Vec<Link>> = part(value, "links")?;
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        if let Some(item_type) = item_type {
            item.item_type = item_type;
            match item_type {
                ItemType::GateRed => item.type_label = "Gate red".to_owned(),
                ItemType::Paths => item.type_label = "Paths".to_owned(),
                _ => {}
            }
        }
        if let Some(summary) = text("summary") {
            item.summary = summary;
        }
        if let Some(cause) = text("cause") {
            item.cause = cause;
        }
        if let Some(question) = text("question") {
            item.question = question;
        }
        if let Some(title) = text("title") {
            item.title = title;
        }
        if impact.is_some() {
            item.impact = impact;
        }
        if let Some(evidence) = evidence {
            item.evidence = evidence;
        }
        if let Some(mut choices) = choices {
            choices.truncate(2);
            super::templates::restore_answers(&mut choices);
            item.choices = choices;
            item.proposal = None;
        }
        if let Some(answerable) = value.get("answerable").and_then(Value::as_bool) {
            item.answerable = answerable;
        }
        if let Some(consequence) = text("answer_consequence") {
            item.answer_consequence = Some(consequence);
        }
        if item.answerable
            && item
                .answer_consequence
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            item.answer_consequence = Some(ANSWER_CONSEQUENCE.to_owned());
        }
        if let Some(links) = links {
            item.links.extend(links);
        }
        Ok(())
    }
    let mut staged = item.clone();
    if parts(&mut staged, value).is_err() {
        return false;
    }
    *item = staged;
    true
}

/// A decision item built in the §S4.3 order: the stored `payload` JSON (a), else the template
/// recogniser for known free text (b) — `run_id` is the leaf's run, for its links — else the §S4.6
/// fallback (c). A payload that does not parse is logged and the next step applies. A notice never
/// takes a payload: it has nothing to answer.
pub fn decision_item_with(
    decision: &OwnerDecision,
    projects: &Projects,
    payload: Option<&str>,
    run_id: Option<u64>,
) -> WaitingItem {
    let mut item = fallback_item(decision, projects);
    if decision.kind != "decision" {
        return item;
    }
    if let Some(raw) = payload.map(str::trim).filter(|raw| !raw.is_empty()) {
        match serde_json::from_str::<Value>(raw) {
            Ok(value) if apply_payload(&mut item, &value) => return finish_payload(item, decision),
            Ok(_) => {
                tracing::warn!(id = %decision.id, "stored waiting payload has the wrong shape");
            }
            Err(error) => {
                tracing::warn!(id = %decision.id, %error, "stored waiting payload is not JSON");
            }
        }
    }
    if let Some(value) = super::templates::recognise(&decision.question, run_id)
        && apply_payload(&mut item, &value)
    {
        return finish_payload(item, decision);
    }
    item
}

/// After a payload: the triage's proposed answer still marks the choice whose answer text it is.
fn finish_payload(mut item: WaitingItem, decision: &OwnerDecision) -> WaitingItem {
    if let Some(proposed) = decision
        .triage
        .proposed_answer
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        item.proposal = link_proposal(
            &mut item.choices,
            proposed,
            decision.triage.citation.as_deref(),
            None,
        );
    }
    item
}
