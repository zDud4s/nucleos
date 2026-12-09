//! Reads the researcher's reply into principles and exam tasks. Pure: nothing is written here.

use super::prompt::{MAX_PRINCIPLES, MAX_TASKS};
use crate::area::exam::TaskKind;

#[derive(Debug, PartialEq)]
pub struct StudyPrinciple {
    pub title: String,
    pub body: String,
    pub source: String,
    pub claim: String,
}

#[derive(Debug, PartialEq)]
pub struct StudyTask {
    pub kind: String,
    pub prompt: String,
    pub answer_key: serde_json::Value,
    pub source_ref: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct StudyOutput {
    pub principles: Vec<StudyPrinciple>,
    pub tasks: Vec<StudyTask>,
    /// Items the reply held that were not usable (uncited principle, malformed task, over the cap).
    pub dropped: usize,
}

#[derive(Debug, PartialEq)]
pub enum ParseError {
    NoJson,
    Malformed(String),
    Empty,
}

fn text(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// The LAST fenced json block, else a reply that is itself a JSON object.
fn json_text(reply: &str) -> Option<String> {
    if let Some(at) = reply.rfind("```json") {
        let rest = &reply[at + "```json".len()..];
        let end = rest.find("```").unwrap_or(rest.len());
        return Some(rest[..end].trim().to_owned());
    }
    let bare = reply.trim();
    bare.starts_with('{').then(|| bare.to_owned())
}

pub fn parse_output(reply: &str) -> Result<StudyOutput, ParseError> {
    let raw = json_text(reply).ok_or(ParseError::NoJson)?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| ParseError::Malformed(e.to_string()))?;
    if !value.is_object() {
        return Err(ParseError::Malformed(
            "the block is not a JSON object".to_owned(),
        ));
    }
    let mut dropped = 0;

    let mut principles = Vec::new();
    for item in value
        .get("principles")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let principle = StudyPrinciple {
            title: text(item, "title"),
            body: text(item, "body"),
            source: text(item, "source"),
            claim: text(item, "claim"),
        };
        // An uncited principle is never admitted.
        if [
            &principle.title,
            &principle.body,
            &principle.source,
            &principle.claim,
        ]
        .iter()
        .any(|field| field.is_empty())
        {
            dropped += 1;
        } else {
            principles.push(principle);
        }
    }
    if principles.len() > MAX_PRINCIPLES {
        dropped += principles.len() - MAX_PRINCIPLES;
        principles.truncate(MAX_PRINCIPLES);
    }

    let mut tasks = Vec::new();
    for item in value
        .get("tasks")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let kind = text(item, "kind");
        let prompt = text(item, "prompt");
        let answer_key = item.get("answer_key").cloned().unwrap_or_default();
        if TaskKind::parse(&kind).is_none() || prompt.is_empty() || !answer_key.is_object() {
            dropped += 1;
            continue;
        }
        let source_ref = Some(text(item, "source_ref")).filter(|s| !s.is_empty());
        tasks.push(StudyTask {
            kind,
            prompt,
            answer_key,
            source_ref,
        });
    }
    if tasks.len() > MAX_TASKS {
        dropped += tasks.len() - MAX_TASKS;
        tasks.truncate(MAX_TASKS);
    }

    if principles.is_empty() && tasks.is_empty() {
        return Err(ParseError::Empty);
    }
    Ok(StudyOutput {
        principles,
        tasks,
        dropped,
    })
}
