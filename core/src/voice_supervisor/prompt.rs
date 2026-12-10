//! The supervisor model's prompt and the plan it answers with (spec §5).
//!
//! The model is woken only for `ask` and `create`. It never holds the token and never calls
//! anything: it answers a [`Plan`] (what to say, what to show, and at most one hot operation), and
//! the supervisor makes the call itself over loopback. The hot set goes in verbatim: the caller
//! passes `route_index::render_prompt_block()`, which is built from `route_index/hot.rs` and the
//! route index (method, path, exact body, example). It is a parameter because `route_index` lives
//! in the daemon binary, not in this library.

use serde::{Deserialize, Serialize};

use super::live_state::{Intent, LiveState};

/// The hot operations a plan may name. Anything else is refused before any call.
pub const HOT_OP_NAMES: [&str; 6] = [
    "create_run",
    "create_job",
    "message_run",
    "list_runs",
    "approve_proposal",
    "cancel_run",
];

/// The one operation a plan asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedAction {
    /// One of [`HOT_OP_NAMES`].
    pub op: String,
    /// The `{id}` of the path, for the operations that have one.
    #[serde(default)]
    pub id: Option<String>,
    /// The request body, exactly as the prompt's hot set states it.
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

/// What the supervisor model answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// One or two sentences to say aloud. For a create: one sentence naming what would open.
    pub speech: String,
    /// The longer text for the screen.
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub action: Option<PlannedAction>,
}

impl PlannedAction {
    /// `(method, path)` of the operation, or `None` for an unknown op or a missing/odd id.
    pub fn route(&self) -> Option<(&'static str, String)> {
        let id = || {
            self.id
                .as_deref()
                .map(str::trim)
                .filter(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
                .map(str::to_string)
        };
        match self.op.as_str() {
            "create_run" => Some(("POST", "/runs".to_string())),
            "create_job" => Some(("POST", "/jobs".to_string())),
            "list_runs" => Some(("GET", "/runs".to_string())),
            "message_run" => Some(("POST", format!("/runs/{}/message", id()?))),
            "approve_proposal" => Some(("POST", format!("/proposals/{}/approve", id()?))),
            "cancel_run" => Some(("POST", format!("/runs/{}/cancel", id()?))),
            _ => None,
        }
    }

    /// Whether this opens new work, which needs the spoken confirmation first.
    pub fn is_create(&self) -> bool {
        matches!(self.op.as_str(), "create_run" | "create_job")
    }
}

/// The supervisor model's prompt for one `ask` or `create` turn.
pub fn build(hot_block: &str, state: &LiveState, intent: Intent, sentence: &str) -> String {
    let mut out = String::from(
        "You are the voice supervisor of NucleOS. Answer with ONE JSON object and nothing else:\n\
{\"speech\": \"<at most two short sentences to say aloud>\", \"detail\": \"<longer text for the \
screen>\", \"action\": null | {\"op\": \"<operation name>\", \"id\": \"<path id or null>\", \
\"body\": <request body or null>}}\n\
Rules: name at most one operation, only from the list below, with its body exactly as stated. \
For create_run or create_job, speech is ONE sentence saying what would open; it opens only after \
the owner confirms. For approve_proposal, speech names what is approved. Never invent ids: use \
only ids from the live runs below or that the owner said. For a plain question, action is null.\n\
Operations:\n",
    );
    out.push_str(hot_block);
    out.push_str("Live runs:\n");
    if state.working.is_empty() {
        out.push_str("(none)\n");
    }
    for (i, row) in state.working.iter().enumerate() {
        out.push_str(&format!("{}. {} {}\n", i + 1, row.id, row.label));
    }
    if !state.focus.ids.is_empty() {
        out.push_str(&format!("On screen: {}\n", state.focus.ids.join(", ")));
    }
    for turn in &state.recent {
        out.push_str(&format!("Earlier: {}\n", turn.sentence));
    }
    let intent = match intent {
        Intent::Create => "create",
        _ => "ask",
    };
    out.push_str(&format!("Intent: {intent}\nOwner said: {sentence}\n"));
    out
}

/// Parses the model's answer: the outermost JSON object in the text, so prose around it is
/// tolerated. `None` when there is no object or it is not a [`Plan`].
pub fn parse_plan(text: &str) -> Option<Plan> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    let plan: Plan = serde_json::from_str(&text[start..=end]).ok()?;
    (!plan.speech.trim().is_empty()).then_some(plan)
}

/// Whether the sentence is one of the confirm words, compared without case, surrounding spaces or
/// trailing punctuation. A sentence that merely contains one is not a confirmation.
pub fn is_confirmation(sentence: &str, confirm_words: &[String]) -> bool {
    let said = normalize(sentence);
    !said.is_empty() && confirm_words.iter().any(|word| normalize(word) == said)
}

fn normalize(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
        .to_lowercase()
}
