//! The classifier request (one question, no preamble, strict JSON schema) and its strict parse.
//! Anything outside the schema is `UNSURE`.

use serde_json::{Value, json};

use super::sections::Section;

/// Owner decision 10.1.
pub const MODEL: &str = "claude-haiku-5-5";
/// `value` must stay under this many chars.
pub const MAX_VALUE_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Answered,
    Superseded,
    Open,
    Unsure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub kind: Kind,
    pub quote: Option<String>,
    pub value: Option<String>,
    pub section: Option<String>,
    pub confidence: Confidence,
}

impl Verdict {
    pub fn unsure() -> Self {
        Self {
            kind: Kind::Unsure,
            quote: None,
            value: None,
            section: None,
            confidence: Confidence::Low,
        }
    }
}

/// A decided answer from the project, offered to the model on rule 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionText {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClassifierRequest {
    pub model: &'static str,
    pub prompt: String,
    pub schema: Value,
}

/// The JSON schema the reply must satisfy.
pub fn reply_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "quote", "value", "section", "confidence"],
        "properties": {
            "verdict": {"enum": ["ANSWERED", "SUPERSEDED", "OPEN", "UNSURE"]},
            "quote": {"type": ["string", "null"]},
            "value": {"type": ["string", "null"], "maxLength": MAX_VALUE_CHARS},
            "section": {"type": ["string", "null"]},
            "confidence": {"enum": ["high", "medium", "low"]}
        }
    })
}

/// One question over the chosen sections. The prompt is the single question: the state, then
/// "Does the text decide this question? If so, quote the exact sentence that decides it."
pub fn build_request(
    question_id: &str,
    question: &str,
    spec_title: &str,
    sections: &[Section],
    decisions: &[DecisionText],
) -> ClassifierRequest {
    let mut p = format!("Spec: {spec_title}\n\n");
    for s in sections {
        p.push_str(&format!("## {}\n{}\n", s.heading, s.body.trim_end()));
    }
    for d in decisions {
        p.push_str(&format!("\n[decision {}]\n{}\n", d.id, d.text.trim_end()));
    }
    p.push_str(&format!(
        "\nQuestion ({question_id}): {question}\n\nDoes the text above decide this question? \
         If so, quote the exact sentence that decides it, copied verbatim. Reply with JSON only: \
         verdict (ANSWERED, SUPERSEDED, OPEN or UNSURE), quote, value (the decision in under \
         {MAX_VALUE_CHARS} characters), section (heading of the quote), confidence (high, medium or low)."
    ));
    ClassifierRequest {
        model: MODEL,
        prompt: p,
        schema: reply_schema(),
    }
}

fn opt_str(v: &Value, key: &str) -> Result<Option<String>, ()> {
    match v.get(key) {
        Some(Value::String(s)) => Ok(Some(s.clone()).filter(|s| !s.trim().is_empty())),
        Some(Value::Null) => Ok(None),
        _ => Err(()),
    }
}

fn parse_strict(reply: &str) -> Result<Verdict, ()> {
    let start = reply.find('{').ok_or(())?;
    let end = reply.rfind('}').ok_or(())?;
    let v: Value = serde_json::from_str(reply.get(start..=end).ok_or(())?).map_err(|_| ())?;
    let kind = match v.get("verdict").and_then(Value::as_str).ok_or(())? {
        "ANSWERED" => Kind::Answered,
        "SUPERSEDED" => Kind::Superseded,
        "OPEN" => Kind::Open,
        "UNSURE" => Kind::Unsure,
        _ => return Err(()),
    };
    let confidence = match v.get("confidence").and_then(Value::as_str).ok_or(())? {
        "high" => Confidence::High,
        "medium" => Confidence::Medium,
        "low" => Confidence::Low,
        _ => return Err(()),
    };
    let (quote, value, section) = (
        opt_str(&v, "quote")?,
        opt_str(&v, "value")?,
        opt_str(&v, "section")?,
    );
    if value
        .as_ref()
        .is_some_and(|s| s.chars().count() > MAX_VALUE_CHARS)
    {
        return Err(());
    }
    let complete = match kind {
        Kind::Answered => quote.is_some() && value.is_some(),
        Kind::Superseded => quote.is_some(),
        _ => true,
    };
    if !complete {
        return Err(());
    }
    Ok(Verdict {
        kind,
        quote,
        value,
        section,
        confidence,
    })
}

/// Parses a model reply; anything outside the schema is `UNSURE`.
pub fn parse_reply(reply: &str) -> Verdict {
    parse_strict(reply).unwrap_or_else(|()| Verdict::unsure())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"{"verdict":"ANSWERED","quote":"No relocation of CARGO_HOME.","value":"no relocation","section":"0.1","confidence":"high"}"#;

    #[test]
    fn parses_a_complete_reply_even_inside_a_fence() {
        let v = parse_reply(&format!("```json\n{GOOD}\n```"));
        assert_eq!(v.kind, Kind::Answered);
        assert_eq!(v.confidence, Confidence::High);
        assert_eq!(v.value.as_deref(), Some("no relocation"));
    }

    #[test]
    fn out_of_schema_is_unsure() {
        for bad in [
            "",
            "not json",
            r#"{"verdict":"MAYBE","quote":null,"value":null,"section":null,"confidence":"high"}"#,
            r#"{"verdict":"ANSWERED","quote":null,"value":"x","section":null,"confidence":"high"}"#,
            r#"{"verdict":"ANSWERED","quote":"q","value":null,"section":null,"confidence":"high"}"#,
            r#"{"verdict":"OPEN","quote":null,"value":null,"section":null,"confidence":"certain"}"#,
            r#"{"verdict":"OPEN","quote":null,"value":null,"confidence":"low"}"#,
        ] {
            assert_eq!(parse_reply(bad), Verdict::unsure(), "{bad}");
        }
    }

    #[test]
    fn long_value_is_out_of_schema() {
        let long = "x".repeat(MAX_VALUE_CHARS + 1);
        let reply = format!(
            r#"{{"verdict":"ANSWERED","quote":"q","value":"{long}","section":null,"confidence":"high"}}"#
        );
        assert_eq!(parse_reply(&reply).kind, Kind::Unsure);
    }

    #[test]
    fn request_is_a_single_question_with_the_fixed_model() {
        let s = Section {
            heading: "Caps".into(),
            body: "Caps per kind.\n".into(),
        };
        let r = build_request("sq-1", "Is there a cap?", "Spec", &[s], &[]);
        assert_eq!(r.model, "claude-haiku-5-5");
        assert!(r.prompt.starts_with("Spec: Spec"));
        assert_eq!(r.prompt.matches("Question (").count(), 1);
        assert_eq!(r.schema["required"].as_array().unwrap().len(), 5);
    }
}
