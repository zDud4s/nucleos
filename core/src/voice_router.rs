//! The voice router (voice-as-supervisor spec §5, §7, §8): a pure function from a `LiveState`
//! snapshot plus one finished turn's transcript to a destination, an intent and a confidence.
//!
//! The router never acts, answers or writes. The model call is behind [`IntentModel`] so fixtures
//! replace it; [`route`] itself is pure and holds every rule the spec writes down:
//!
//! * `steer` sends the raw sentence to a live run or job; no large model in the path.
//! * `ask` goes to the supervisor, read-only.
//! * `create` states back what it would open and opens only on a yes.
//! * `correct` inherits the previous turn's destination and degrades to `ask` when there is none.
//! * Below the confidence threshold (a parameter, never a constant) it asks aloud.
//! * An id is never parsed from the sentence when the state contains it: the destination resolves
//!   against `LiveState.working`, and an id matching nothing alive is a spoken question, never a call.
//! * Ollama down: every turn goes to the focused chat, announced once.

use serde::{Deserialize, Serialize};

/// Bounds from §5. They keep the prompt small enough to stay sub-second.
pub const MAX_WORKING: usize = 10;
pub const MAX_FOCUS: usize = 2;
pub const MAX_RECENT: usize = 6;

/// What the owner wants done with the sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Steer,
    Ask,
    Create,
    Correct,
}

/// Where a turn went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Destination {
    Run(String),
    Job(String),
    Chat(String),
    NewWork,
    /// `ask` may have no destination at all.
    Nothing,
}

/// One live run or job, with its most recent feed line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingRow {
    pub id: String,
    /// `"run"` or `"job"`.
    pub kind: String,
    pub project: String,
    pub last_line: String,
}

/// The chat the shell has open, and the destination of the previous turn: two ids at most.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Focus {
    pub chat: Option<String>,
    pub previous: Option<Destination>,
}

/// One past turn of this session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTurn {
    pub sentence: String,
    pub destination: Destination,
    pub intent: Intent,
}

/// Snapshot assembled fresh each turn. Nothing here caches or holds one between turns, because a
/// snapshot one turn old is how the router steers into a run that has ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveState {
    pub working: Vec<WorkingRow>,
    pub focus: Focus,
    pub recent: Vec<RecentTurn>,
}

/// Reads the state from the public API routes the screen already calls (never an internal shortcut).
#[async_trait::async_trait]
pub trait StateFetcher: Send + Sync {
    /// Live runs and jobs, any order; the assembler sorts and truncates.
    async fn working(&self) -> std::io::Result<Vec<(WorkingRow, i64)>>;
    /// The chat the shell has open, if any.
    async fn focused_chat(&self) -> std::io::Result<Option<String>>;
}

/// Builds a `LiveState` from the fetcher on every call. `session` is the caller's own turn log
/// (the fetcher serves server state; the session log is the router's client's memory).
/// Rows arrive paired with an activity stamp (larger = more recent).
pub async fn assemble<F: StateFetcher + ?Sized>(
    fetcher: &F,
    previous: Option<Destination>,
    session: &[RecentTurn],
) -> std::io::Result<LiveState> {
    let mut rows = fetcher.working().await?;
    rows.sort_by_key(|row| std::cmp::Reverse(row.1));
    rows.truncate(MAX_WORKING);
    let chat = fetcher.focused_chat().await?;
    let start = session.len().saturating_sub(MAX_RECENT);
    Ok(LiveState {
        working: rows.into_iter().map(|(row, _)| row).collect(),
        focus: Focus { chat, previous },
        recent: session[start..].to_vec(),
    })
}

/// What the model says. `target` is the model's reading of which row is meant; it is only ever
/// matched against `LiveState.working`, never trusted as an id on its own.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ModelOutput {
    pub intent: Intent,
    #[serde(default)]
    pub target: Option<String>,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUnavailable(pub String);

/// The model call, behind a trait so fixtures can stand in for Ollama.
#[async_trait::async_trait]
pub trait IntentModel: Send + Sync {
    async fn classify(
        &self,
        state: &LiveState,
        transcript: &str,
    ) -> Result<ModelOutput, ModelUnavailable>;
}

/// What the caller should do with the turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Raw sentence to `POST /runs/{id}/message`.
    Steer { destination: Destination },
    /// The supervisor answers, read-only.
    Ask { destination: Destination },
    /// Say back what would be opened; open only on a yes.
    CreateProposal,
    /// Speak this question; make no call.
    AskAloud { question: String },
    /// Router blind: send to the focused chat. `announce` is true only the first time.
    FocusedChat {
        chat: Option<String>,
        announce: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Routed {
    pub intent: Option<Intent>,
    pub confidence: f32,
    pub action: Action,
}

fn ask_aloud(intent: Option<Intent>, confidence: f32, question: String) -> Routed {
    Routed {
        intent,
        confidence,
        action: Action::AskAloud { question },
    }
}

fn resolve<'a>(state: &'a LiveState, target: &str) -> Option<&'a WorkingRow> {
    state.working.iter().find(|row| row.id == target)
}

fn row_destination(row: &WorkingRow) -> Destination {
    if row.kind == "job" {
        Destination::Job(row.id.clone())
    } else {
        Destination::Run(row.id.clone())
    }
}

fn is_alive(state: &LiveState, dest: &Destination) -> bool {
    match dest {
        Destination::Run(id) | Destination::Job(id) => resolve(state, id).is_some(),
        Destination::Chat(id) => state.focus.chat.as_deref() == Some(id.as_str()),
        Destination::NewWork | Destination::Nothing => true,
    }
}

/// The pure router. `model` is the model's answer or its failure; `announced_down` is whether the
/// "model is down" notice was already spoken this session.
pub fn route(
    state: &LiveState,
    model: Result<ModelOutput, ModelUnavailable>,
    threshold: f32,
    announced_down: bool,
) -> Routed {
    let out = match model {
        Ok(out) => out,
        Err(_) => {
            return Routed {
                intent: None,
                confidence: 0.0,
                action: Action::FocusedChat {
                    chat: state.focus.chat.clone(),
                    announce: !announced_down,
                },
            };
        }
    };
    let conf = out.confidence;
    if conf < threshold {
        let question = match out.target.as_deref().and_then(|t| resolve(state, t)) {
            Some(row) => format!("Is that for the {} run?", row.project),
            None => "Which one do you mean?".to_string(),
        };
        return ask_aloud(Some(out.intent), conf, question);
    }
    match out.intent {
        Intent::Create => Routed {
            intent: Some(Intent::Create),
            confidence: conf,
            action: Action::CreateProposal,
        },
        Intent::Ask => {
            let destination = match out.target.as_deref() {
                None => Destination::Nothing,
                Some(t) => match resolve(state, t) {
                    Some(row) => row_destination(row),
                    None => return ask_aloud(Some(Intent::Ask), conf, unknown_id_question(t)),
                },
            };
            Routed {
                intent: Some(Intent::Ask),
                confidence: conf,
                action: Action::Ask { destination },
            }
        }
        Intent::Steer => match out.target.as_deref() {
            None => ask_aloud(Some(Intent::Steer), conf, "Which run should I tell?".into()),
            Some(t) => match resolve(state, t) {
                Some(row) => Routed {
                    intent: Some(Intent::Steer),
                    confidence: conf,
                    action: Action::Steer {
                        destination: row_destination(row),
                    },
                },
                None => ask_aloud(Some(Intent::Steer), conf, unknown_id_question(t)),
            },
        },
        Intent::Correct => match &state.focus.previous {
            // No previous turn: degrade to ask rather than guess.
            None => Routed {
                intent: Some(Intent::Ask),
                confidence: conf,
                action: Action::Ask {
                    destination: Destination::Nothing,
                },
            },
            Some(prev) if !is_alive(state, prev) => ask_aloud(
                Some(Intent::Correct),
                conf,
                "The run you spoke to before has ended. Which one do you mean?".into(),
            ),
            Some(prev) => Routed {
                intent: Some(Intent::Correct),
                confidence: conf,
                action: Action::Steer {
                    destination: prev.clone(),
                },
            },
        },
    }
}

fn unknown_id_question(id: &str) -> String {
    format!("I don't see {id} running. Which one do you mean?")
}

/// Approving a proposal by id: a proposal id is not in the working set, so the call must name what
/// it approves before it is made. The caller speaks this, then calls.
pub fn approval_announcement(proposal_id: &str, summary: &str) -> String {
    format!("Approving proposal {proposal_id}: {summary}")
}

/// Parses the model's JSON answer; anything that is not a valid verdict counts as unavailable.
pub fn parse_model_output(text: &str) -> Result<ModelOutput, ModelUnavailable> {
    let mut out: ModelOutput = serde_json::from_str(text.trim())
        .map_err(|e| ModelUnavailable(format!("unparseable router answer: {e}")))?;
    if !out.confidence.is_finite() {
        return Err(ModelUnavailable("non-finite confidence".into()));
    }
    out.confidence = out.confidence.clamp(0.0, 1.0);
    Ok(out)
}

fn build_prompt(state: &LiveState, transcript: &str) -> String {
    let ids: Vec<&str> = state.working.iter().map(|r| r.id.as_str()).collect();
    let state_json = serde_json::to_string(state).unwrap_or_default();
    format!(
        "You route one spoken sentence. Answer ONLY JSON: \
         {{\"intent\":\"steer|ask|create|correct\",\"target\":<id from working or null>,\"confidence\":0..1}}.\n\
         Live ids: {ids:?}\nState: {state_json}\nSentence: {transcript}"
    )
}

/// The production model: local `qwen3.5:4b` through the shared `ollama_chat`.
pub struct OllamaIntentModel {
    pub client: reqwest::Client,
    pub base_url: String,
    pub model: String,
}

#[async_trait::async_trait]
impl IntentModel for OllamaIntentModel {
    async fn classify(
        &self,
        state: &LiveState,
        transcript: &str,
    ) -> Result<ModelOutput, ModelUnavailable> {
        let text = crate::execution::runner::ollama_chat(
            &self.client,
            &self.base_url,
            &self.model,
            &build_prompt(state, transcript),
            serde_json::json!({"num_ctx": crate::models::local_ctx::local_num_ctx(), "temperature": 0}),
            Some(serde_json::json!("json")),
            false,
        )
        .await
        .map_err(|e| ModelUnavailable(e.to_string()))?;
        parse_model_output(&text)
    }
}

/// One whole turn: classify, then route.
pub async fn route_turn<M: IntentModel + ?Sized>(
    model: &M,
    state: &LiveState,
    transcript: &str,
    threshold: f32,
    announced_down: bool,
) -> Routed {
    route(
        state,
        model.classify(state, transcript).await,
        threshold,
        announced_down,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: &str, project: &str) -> WorkingRow {
        WorkingRow {
            id: id.into(),
            kind: kind.into(),
            project: project.into(),
            last_line: "x".into(),
        }
    }

    fn state() -> LiveState {
        LiveState {
            working: vec![row("12", "run", "calendar"), row("7", "job", "mail")],
            focus: Focus {
                chat: Some("chat-1".into()),
                previous: Some(Destination::Run("12".into())),
            },
            recent: vec![],
        }
    }

    fn out(
        intent: Intent,
        target: Option<&str>,
        confidence: f32,
    ) -> Result<ModelOutput, ModelUnavailable> {
        Ok(ModelOutput {
            intent,
            target: target.map(String::from),
            confidence,
        })
    }

    /// Thresholds the shape tests run under: shape must not depend on the number.
    const THRESHOLDS: [f32; 3] = [0.3, 0.5, 0.8];

    #[test]
    fn below_threshold_asks_above_chooses() {
        for t in THRESHOLDS {
            let low = route(&state(), out(Intent::Steer, Some("12"), t - 0.1), t, false);
            assert!(matches!(low.action, Action::AskAloud { .. }), "t={t}");
            let high = route(&state(), out(Intent::Steer, Some("12"), t + 0.1), t, false);
            assert_eq!(
                high.action,
                Action::Steer {
                    destination: Destination::Run("12".into())
                },
                "t={t}"
            );
        }
    }

    #[test]
    fn steer_resolves_against_working_and_kind() {
        let r = route(&state(), out(Intent::Steer, Some("7"), 0.99), 0.5, false);
        assert_eq!(
            r.action,
            Action::Steer {
                destination: Destination::Job("7".into())
            }
        );
    }

    #[test]
    fn id_matching_nothing_alive_is_a_question_never_a_call() {
        for intent in [Intent::Steer, Intent::Ask] {
            let r = route(&state(), out(intent, Some("20"), 0.99), 0.5, false);
            assert!(matches!(r.action, Action::AskAloud { .. }), "{intent:?}");
        }
    }

    #[test]
    fn steer_without_target_asks() {
        let r = route(&state(), out(Intent::Steer, None, 0.99), 0.5, false);
        assert!(matches!(r.action, Action::AskAloud { .. }));
    }

    #[test]
    fn ask_may_have_no_destination() {
        let r = route(&state(), out(Intent::Ask, None, 0.9), 0.5, false);
        assert_eq!(
            r.action,
            Action::Ask {
                destination: Destination::Nothing
            }
        );
    }

    #[test]
    fn create_proposes_and_opens_nothing() {
        let r = route(&state(), out(Intent::Create, None, 0.9), 0.5, false);
        assert_eq!(r.action, Action::CreateProposal);
    }

    #[test]
    fn correct_inherits_previous_destination_ignoring_model_target() {
        let r = route(&state(), out(Intent::Correct, Some("7"), 0.9), 0.5, false);
        assert_eq!(
            r.action,
            Action::Steer {
                destination: Destination::Run("12".into())
            }
        );
    }

    #[test]
    fn correct_without_previous_degrades_to_ask() {
        let mut s = state();
        s.focus.previous = None;
        let r = route(&s, out(Intent::Correct, None, 0.9), 0.5, false);
        assert_eq!(r.intent, Some(Intent::Ask));
        assert_eq!(
            r.action,
            Action::Ask {
                destination: Destination::Nothing
            }
        );
    }

    #[test]
    fn correct_to_ended_run_asks_instead_of_calling() {
        let mut s = state();
        s.focus.previous = Some(Destination::Run("99".into()));
        let r = route(&s, out(Intent::Correct, None, 0.9), 0.5, false);
        assert!(matches!(r.action, Action::AskAloud { .. }));
    }

    #[test]
    fn model_down_goes_to_focused_chat_announced_once() {
        let down = || Err(ModelUnavailable("refused".into()));
        let first = route(&state(), down(), 0.5, false);
        assert_eq!(
            first.action,
            Action::FocusedChat {
                chat: Some("chat-1".into()),
                announce: true
            }
        );
        let second = route(&state(), down(), 0.5, true);
        assert_eq!(
            second.action,
            Action::FocusedChat {
                chat: Some("chat-1".into()),
                announce: false
            }
        );
    }

    #[test]
    fn unparseable_answer_counts_as_down() {
        assert!(parse_model_output("not json").is_err());
        assert!(
            parse_model_output(r#"{"intent":"steer","target":"12","confidence":2.0}"#)
                .unwrap()
                .confidence
                <= 1.0
        );
    }

    #[test]
    fn approval_names_what_is_approved() {
        let s = approval_announcement("p-4", "add retry to mailer");
        assert!(s.contains("p-4") && s.contains("add retry to mailer"));
    }

    struct Fetcher;
    #[async_trait::async_trait]
    impl StateFetcher for Fetcher {
        async fn working(&self) -> std::io::Result<Vec<(WorkingRow, i64)>> {
            Ok((0..15)
                .map(|i| (row(&i.to_string(), "run", "p"), i))
                .collect())
        }
        async fn focused_chat(&self) -> std::io::Result<Option<String>> {
            Ok(Some("c".into()))
        }
    }

    #[tokio::test]
    async fn assembler_bounds_and_orders_fresh() {
        let session: Vec<RecentTurn> = (0..9)
            .map(|i| RecentTurn {
                sentence: i.to_string(),
                destination: Destination::NewWork,
                intent: Intent::Ask,
            })
            .collect();
        let s = assemble(&Fetcher, Some(Destination::Run("3".into())), &session)
            .await
            .unwrap();
        assert_eq!(s.working.len(), MAX_WORKING);
        assert_eq!(s.working[0].id, "14");
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0].sentence, "3");
        assert_eq!(s.focus.chat.as_deref(), Some("c"));
    }

    struct Down;
    #[async_trait::async_trait]
    impl IntentModel for Down {
        async fn classify(&self, _: &LiveState, _: &str) -> Result<ModelOutput, ModelUnavailable> {
            Err(ModelUnavailable("down".into()))
        }
    }

    #[tokio::test]
    async fn route_turn_with_model_down() {
        let r = route_turn(&Down, &state(), "hello", 0.5, false).await;
        assert!(matches!(
            r.action,
            Action::FocusedChat { announce: true, .. }
        ));
    }
}
