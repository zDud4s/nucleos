//! The router: one closed sentence plus the `LiveState` in, a `RouteDecision` out.
//!
//! [`route`] is pure — no I/O, no clock. The small model call is somebody else's: they send
//! [`build_prompt`] with [`output_schema`] as the constrained output format, parse the reply into a
//! [`ModelOutput`] and hand it here. What this file decides is what the model's answer is allowed
//! to become: ids are resolved only against `LiveState.working`, ambiguity asks, low confidence
//! asks, and `correct` inherits the previous turn or degrades to `ask`.

use super::live_state::{Destination, Intent, LiveState};
use crate::config::VoiceConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A reference the model makes to a live run. Never parsed out of the sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetRef {
    /// 1-based position in the snapshot's `working` rows.
    Row(u32),
    /// A run id, which must be one of the snapshot's.
    Id(String),
}

/// What the router model is constrained to return (JSON schema, not free prompt).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelOutput {
    pub intent: Intent,
    /// Every run the sentence could plausibly be about; empty when it is about none.
    #[serde(default)]
    pub targets: Vec<TargetRef>,
    /// 0.0 to 1.0.
    pub confidence: f32,
}

/// Why there is no `ModelOutput`: the model is down, or answered off-schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouterUnavailable;

/// Knobs for [`route`]. The threshold is a parameter, not a constant (spec §4.3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RoutePolicy {
    /// Below this the router asks. 0.0 to 1.0.
    pub threshold: f32,
}

impl RoutePolicy {
    pub fn from_config(config: &VoiceConfig) -> Self {
        Self {
            threshold: f32::from(config.router_confidence_percent.min(100)) / 100.0,
        }
    }
}

/// The call the supervisor branch makes for `steer`: the raw sentence to a live run, no big model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerCall {
    pub run_id: String,
    pub message: String,
}

impl SteerCall {
    /// `POST /runs/{id}/message`.
    pub fn path(&self) -> String {
        format!("/runs/{}/message", self.run_id)
    }
    /// The `origin` this call is stamped with.
    pub const ORIGIN: &'static str = "voice";
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub destination: Destination,
    pub intent: Intent,
    pub confidence: f32,
    /// The router model was unavailable and everything fell back to the focused chat. Spoken once,
    /// and recorded on the turn.
    pub degraded: bool,
    /// The sentence as said, kept so a steer can be sent verbatim.
    pub sentence: String,
}

impl RouteDecision {
    /// Some only for a `steer` that resolved to a live run.
    pub fn steer_call(&self) -> Option<SteerCall> {
        match (&self.intent, &self.destination) {
            (Intent::Steer, Destination::Run(id)) => Some(SteerCall {
                run_id: id.clone(),
                message: self.sentence.clone(),
            }),
            _ => None,
        }
    }

    /// A spoken question and no call.
    pub fn question(&self) -> Option<&str> {
        match &self.destination {
            Destination::Question(text) => Some(text),
            _ => None,
        }
    }
}

/// The JSON schema the router model's output is constrained by.
pub fn output_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(ModelOutput)).unwrap_or(serde_json::Value::Null)
}

/// The prompt for the router model: the snapshot rows numbered from 1, then the sentence.
pub fn build_prompt(state: &LiveState, sentence: &str) -> String {
    let mut out = String::from(
        "Route one spoken sentence. Reply with JSON only. intent: steer (message a running run), \
ask (a question), create (start new work), correct (fix the previous turn). List in targets \
every run row it could be about, by row number or id; never invent one.\nRuns:\n",
    );
    if state.working.is_empty() {
        out.push_str("(none)\n");
    }
    for (i, row) in state.working.iter().enumerate() {
        out.push_str(&format!("{}. {} {}\n", i + 1, row.id, row.label));
    }
    out.push_str("Sentence: ");
    out.push_str(sentence);
    out
}

fn ask(question: impl Into<String>) -> Destination {
    Destination::Question(question.into())
}

/// Decides one turn. Pure.
pub fn route(
    state: &LiveState,
    sentence: &str,
    output: Result<ModelOutput, RouterUnavailable>,
    policy: &RoutePolicy,
) -> RouteDecision {
    let decision = |destination, intent, confidence| RouteDecision {
        destination,
        intent,
        confidence,
        degraded: false,
        sentence: sentence.to_string(),
    };

    let Ok(output) = output else {
        return RouteDecision {
            degraded: true,
            ..decision(Destination::FocusedChat, Intent::Ask, 0.0)
        };
    };
    // NaN compares false with everything, so it must not slip past the threshold.
    let confidence = if output.confidence.is_nan() {
        0.0
    } else {
        output.confidence.clamp(0.0, 1.0)
    };

    // Resolve references only against the snapshot.
    let mut ids: Vec<String> = Vec::new();
    for target in &output.targets {
        let resolved = match target {
            TargetRef::Row(n) => (*n as usize)
                .checked_sub(1)
                .and_then(|i| state.working.get(i)),
            TargetRef::Id(id) => state.row_by_id(id),
        };
        match resolved {
            Some(row) => {
                if !ids.contains(&row.id) {
                    ids.push(row.id.clone());
                }
            }
            None => {
                let what = match target {
                    TargetRef::Row(n) => format!("row {n}"),
                    TargetRef::Id(id) => format!("run {id}"),
                };
                return decision(
                    ask(format!(
                        "I can't find {what} among what's running. Which one do you mean?"
                    )),
                    Intent::Ask,
                    confidence,
                );
            }
        }
    }

    let (intent, destination) = match output.intent {
        Intent::Steer => match ids.as_slice() {
            [only] => (Intent::Steer, Destination::Run(only.clone())),
            [] => (Intent::Ask, ask("Which run should I send that to?")),
            _ => (
                Intent::Ask,
                ask("That could be more than one run. Which one do you mean?"),
            ),
        },
        Intent::Ask => (Intent::Ask, Destination::Supervisor),
        Intent::Create => (Intent::Create, Destination::Supervisor),
        Intent::Correct => match &state.focus.previous {
            Some(prev) if !matches!(prev.destination, Destination::Question(_)) => {
                (Intent::Correct, prev.destination.clone())
            }
            _ => (Intent::Ask, Destination::Supervisor),
        },
    };

    if confidence < policy.threshold && !matches!(destination, Destination::Question(_)) {
        return decision(
            ask("I'm not sure I got that. Can you say it again?"),
            Intent::Ask,
            confidence,
        );
    }
    decision(destination, intent, confidence)
}

#[cfg(test)]
#[path = "../../tests/voice_router.rs"]
mod voice_router_tests;
