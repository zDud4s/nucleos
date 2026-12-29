//! Fixtures for the pure voice router: ambiguity asks, `correct` inherits or degrades, a missing id
//! asks aloud, and the confidence threshold is a parameter.

use crate::config::VoiceConfig;
use crate::voice_supervisor::live_state::*;
use crate::voice_supervisor::router::*;

fn row(id: &str, label: &str) -> WorkingRow {
    WorkingRow {
        id: id.into(),
        label: label.into(),
    }
}

fn state(previous: Option<PreviousTurn>) -> LiveState {
    LiveState::build(
        vec![row("12", "fix login"), row("20", "write docs")],
        Focus {
            ids: vec!["12".into()],
            previous,
        },
        vec![],
    )
}

fn out(
    intent: Intent,
    targets: Vec<TargetRef>,
    confidence: f32,
) -> Result<ModelOutput, RouterUnavailable> {
    Ok(ModelOutput {
        intent,
        targets,
        confidence,
    })
}

fn policy() -> RoutePolicy {
    RoutePolicy::from_config(&VoiceConfig::default())
}

#[test]
fn a_clear_steer_goes_to_the_run_without_the_large_model() {
    let d = route(
        &state(None),
        "use postgres",
        out(Intent::Steer, vec![TargetRef::Row(1)], 0.97),
        &policy(),
    );
    assert_eq!(d.destination, Destination::Run("12".into()));
    let call = d.steer_call().expect("steer call");
    assert_eq!(call.path(), "/runs/12/message");
    assert_eq!(call.message, "use postgres");
    assert_eq!(SteerCall::ORIGIN, "voice");
}

#[test]
fn more_than_one_candidate_asks() {
    let targets = vec![TargetRef::Row(1), TargetRef::Id("20".into())];
    let d = route(
        &state(None),
        "tell it to stop",
        out(Intent::Steer, targets, 0.99),
        &policy(),
    );
    assert!(d.question().is_some());
    assert!(d.steer_call().is_none());
}

#[test]
fn a_steer_with_no_candidate_asks() {
    let d = route(
        &state(None),
        "make it faster",
        out(Intent::Steer, vec![], 0.99),
        &policy(),
    );
    assert!(d.question().is_some());
}

#[test]
fn a_nonexistent_id_is_a_question_and_no_call() {
    for target in [
        TargetRef::Id("21".into()),
        TargetRef::Row(3),
        TargetRef::Row(0),
    ] {
        let d = route(
            &state(None),
            "stop run 21",
            out(Intent::Steer, vec![target], 0.99),
            &policy(),
        );
        assert!(d.question().is_some());
        assert!(d.steer_call().is_none());
    }
}

#[test]
fn correct_inherits_the_previous_turn() {
    let prev = PreviousTurn {
        destination: Destination::Run("20".into()),
        intent: Intent::Steer,
    };
    let d = route(
        &state(Some(prev)),
        "no, I meant the other",
        out(Intent::Correct, vec![], 0.95),
        &policy(),
    );
    assert_eq!(d.intent, Intent::Correct);
    assert_eq!(d.destination, Destination::Run("20".into()));
}

#[test]
fn correct_with_no_previous_turn_degrades_to_ask() {
    let d = route(
        &state(None),
        "no, the other",
        out(Intent::Correct, vec![], 0.95),
        &policy(),
    );
    assert_eq!(d.intent, Intent::Ask);
    assert_eq!(d.destination, Destination::Supervisor);
}

#[test]
fn correct_after_a_question_degrades_to_ask() {
    let prev = PreviousTurn {
        destination: Destination::Question("which?".into()),
        intent: Intent::Ask,
    };
    let d = route(
        &state(Some(prev)),
        "the first",
        out(Intent::Correct, vec![], 0.95),
        &policy(),
    );
    assert_eq!(d.intent, Intent::Ask);
}

#[test]
fn the_threshold_is_a_parameter() {
    let model = || out(Intent::Create, vec![], 0.6);
    let strict = RoutePolicy { threshold: 0.9 };
    let loose = RoutePolicy { threshold: 0.5 };
    assert!(
        route(&state(None), "open a run", model(), &strict)
            .question()
            .is_some()
    );
    let d = route(&state(None), "open a run", model(), &loose);
    assert_eq!(d.destination, Destination::Supervisor);
    assert_eq!(d.intent, Intent::Create);
}

#[test]
fn the_default_threshold_comes_from_config_and_is_high() {
    let config = VoiceConfig {
        router_confidence_percent: 75,
        ..VoiceConfig::default()
    };
    assert!((RoutePolicy::from_config(&config).threshold - 0.75).abs() < 1e-6);
    assert!(policy().threshold >= 0.85);
}

#[test]
fn nan_confidence_asks() {
    let d = route(
        &state(None),
        "hmm",
        out(Intent::Ask, vec![], f32::NAN),
        &policy(),
    );
    assert!(d.question().is_some());
}

#[test]
fn ollama_down_degrades_to_the_focused_chat() {
    let d = route(&state(None), "anything", Err(RouterUnavailable), &policy());
    assert!(d.degraded);
    assert_eq!(d.destination, Destination::FocusedChat);
    assert!(d.steer_call().is_none());
}

#[test]
fn live_state_respects_its_limits() {
    let working = (0..15).map(|i| row(&i.to_string(), "x")).collect();
    let recent = (0..9)
        .map(|i| RecentTurn {
            sentence: i.to_string(),
        })
        .collect();
    let focus = Focus {
        ids: vec!["1".into(), "2".into(), "3".into()],
        previous: None,
    };
    let s = LiveState::build(working, focus, recent);
    assert_eq!(s.working.len(), 10);
    assert_eq!(s.focus.ids.len(), 2);
    assert_eq!(s.recent.len(), 6);
    assert_eq!(s.recent[0].sentence, "3");
}

#[test]
fn the_output_schema_names_the_three_fields_and_the_prompt_numbers_rows() {
    let schema = output_schema().to_string();
    for field in ["intent", "targets", "confidence"] {
        assert!(schema.contains(field), "{field}");
    }
    let prompt = build_prompt(&state(None), "hello");
    assert!(prompt.contains("1. 12 fix login"));
    assert!(prompt.contains("2. 20 write docs"));
}
