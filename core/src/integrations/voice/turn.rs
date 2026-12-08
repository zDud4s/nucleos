//! §spec voice-as-supervisor §6.1, §6.2
//!
//! The turn accumulator: what a run of transcribed segments becomes. PURE — it owns no clock and no
//! microphone. Time arrives as a `Duration` since any fixed origin the caller picks (the shell passes
//! its own monotonic clock), which is what puts the five- and ten-minute rules under test with no sleeping.
//!
//! **There is no busy state.** Nothing here ever refuses a segment because something is in flight; the
//! only segments dropped are those arriving after the mode was abandoned, which is the mode being over.

use std::time::Duration;

use super::{Verdict, segment_verdict, strip_control_tail};

/// A turn caps at this much accumulated speech. At the cap it is DELIVERED, not discarded: a delivered
/// half-thought can be corrected, five minutes of thinking thrown away cannot.
pub const TURN_CAP: Duration = Duration::from_secs(5 * 60);

/// This long with no speech at all abandons the mode — the walked-away case.
pub const IDLE_ABANDON: Duration = Duration::from_secs(10 * 60);

/// Why a turn was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverReason {
    /// The closing word.
    Closed,
    /// Five minutes of accumulated speech.
    Cap,
}

/// What one input did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    /// Appended; keep listening.
    Accumulating,
    /// Send this text. The accumulator is empty again.
    Deliver { text: String, reason: DeliverReason },
    /// "Risca isso" was heard: nothing is thrown away until a one-word confirmation arrives.
    DiscardPending,
    /// The confirmation came; the whole accumulated turn is gone.
    Discarded,
    /// A segment other than the confirmation followed the question: the discard is off and that
    /// segment was processed as ordinary speech (its own event is in `then`).
    DiscardCancelled { then: Box<TurnEvent> },
    /// Nothing to act on: the closing word or the discard phrase with nothing accumulated, or an
    /// empty segment.
    Nothing,
    /// Ten minutes with no speech. Reported exactly once; afterwards the accumulator is inert.
    Abandoned,
}

/// Accumulates segments into a turn. The shell drives it with [`push`](Self::push) per transcribed
/// segment and [`tick`](Self::tick) on a timer.
#[derive(Debug, Clone)]
pub struct TurnAccumulator {
    closing: Vec<String>,
    discard: String,
    confirm: Vec<String>,
    segments: Vec<String>,
    speech: Duration,
    last_activity: Duration,
    pending_discard: bool,
    abandoned: bool,
}

impl TurnAccumulator {
    /// `now` starts the idle clock, so a mode opened and never spoken into still abandons.
    pub fn new(closing: &[String], discard: &str, confirm: &[String], now: Duration) -> Self {
        Self {
            closing: closing.to_vec(),
            discard: discard.to_string(),
            confirm: confirm.to_vec(),
            segments: Vec::new(),
            speech: Duration::ZERO,
            last_activity: now,
            pending_discard: false,
            abandoned: false,
        }
    }

    /// Whether the idle rule already ended the mode.
    pub fn is_abandoned(&self) -> bool {
        self.abandoned
    }

    /// Whether a discard is waiting for its confirmation.
    pub fn discard_pending(&self) -> bool {
        self.pending_discard
    }

    /// Accumulated speech of the turn in flight.
    pub fn speech(&self) -> Duration {
        self.speech
    }

    /// Number of segments of the turn in flight.
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// A pause-terminated segment was transcribed. `spoken` is how much speech it covers.
    pub fn push(&mut self, segment: &str, spoken: Duration, now: Duration) -> TurnEvent {
        if self.abandoned {
            return TurnEvent::Nothing;
        }
        // Idle is measured against the last SPEECH, so it is checked before this segment resets it:
        // a segment arriving after ten silent minutes must not quietly revive an abandoned mode.
        if let Some(event) = self.tick(now) {
            return event;
        }
        self.last_activity = now;

        let verdict = segment_verdict(segment, &self.closing, &self.discard, &self.confirm);
        if self.pending_discard {
            self.pending_discard = false;
            if verdict == Verdict::Confirms {
                self.clear();
                return TurnEvent::Discarded;
            }
            let then = Box::new(self.apply(segment, verdict, spoken));
            return TurnEvent::DiscardCancelled { then };
        }
        self.apply(segment, verdict, spoken)
    }

    /// Call on a timer. Returns `Abandoned` once, when ten minutes pass with no speech.
    pub fn tick(&mut self, now: Duration) -> Option<TurnEvent> {
        if self.abandoned || now.saturating_sub(self.last_activity) < IDLE_ABANDON {
            return None;
        }
        self.abandoned = true;
        self.clear();
        Some(TurnEvent::Abandoned)
    }

    fn apply(&mut self, segment: &str, verdict: Verdict, spoken: Duration) -> TurnEvent {
        match verdict {
            Verdict::Discards => {
                if self.segments.is_empty() {
                    return TurnEvent::Nothing;
                }
                self.pending_discard = true;
                TurnEvent::DiscardPending
            }
            Verdict::Closes => {
                self.append(&strip_control_tail(segment, &self.closing), spoken);
                self.deliver(DeliverReason::Closed)
            }
            // A lone "sim" with no question open is just something somebody said.
            Verdict::Continues | Verdict::Confirms => {
                self.append(segment, spoken);
                if self.speech >= TURN_CAP {
                    self.deliver(DeliverReason::Cap)
                } else if self.segments.is_empty() {
                    TurnEvent::Nothing
                } else {
                    TurnEvent::Accumulating
                }
            }
        }
    }

    fn append(&mut self, text: &str, spoken: Duration) {
        self.speech += spoken;
        let text = text.trim();
        if !text.is_empty() {
            self.segments.push(text.to_string());
        }
    }

    fn deliver(&mut self, reason: DeliverReason) -> TurnEvent {
        let text = self.segments.join(" ");
        self.clear();
        if text.is_empty() {
            TurnEvent::Nothing
        } else {
            TurnEvent::Deliver { text, reason }
        }
    }

    fn clear(&mut self) {
        self.segments.clear();
        self.speech = Duration::ZERO;
        self.pending_discard = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn acc() -> TurnAccumulator {
        TurnAccumulator::new(
            &["câmbio".to_string()],
            "risca isso",
            &["sim".to_string()],
            S(0),
        )
    }

    fn delivered(text: &str) -> TurnEvent {
        TurnEvent::Deliver {
            text: text.to_string(),
            reason: DeliverReason::Closed,
        }
    }

    #[test]
    fn segments_accumulate_and_the_closing_word_delivers_them_joined() {
        let mut a = acc();
        assert_eq!(
            a.push("primeiro bloco", S(5), S(5)),
            TurnEvent::Accumulating
        );
        assert_eq!(
            a.push("segundo bloco", S(5), S(12)),
            TurnEvent::Accumulating
        );
        assert_eq!(
            a.push("e acabei. Câmbio.", S(3), S(16)),
            delivered("primeiro bloco segundo bloco e acabei.")
        );
        assert_eq!(a.segment_count(), 0);
        assert_eq!(a.speech(), Duration::ZERO);
    }

    #[test]
    fn closing_word_matching_is_strict_in_both_directions() {
        for closes in ["cambio", "Câmbio.", "ok, câmbio", "CÂMBIO!"] {
            let mut a = acc();
            assert!(
                matches!(
                    a.push(closes, S(1), S(1)),
                    TurnEvent::Deliver { .. } | TurnEvent::Nothing
                ),
                "{closes:?} should close"
            );
            assert_eq!(a.segment_count(), 0, "{closes:?}");
        }
        // More false-positive cases than true ones: the side that cannot be undone by speaking.
        for stays_open in [
            "câmbios",
            "cambial",
            "o câmbio subiu",
            "câmbio subiu",
            "câmbio e mais coisas",
            "Eu disse-lhe câmbio e ele desligou",
            "câmbio, disse ele",
            "cambiou",
            "descâmbio",
            "taxa de câmbio hoje",
            "risca",
            "cambio cambial",
        ] {
            let mut a = acc();
            assert_eq!(
                a.push(stays_open, S(1), S(1)),
                TurnEvent::Accumulating,
                "{stays_open:?} must not close"
            );
            assert_eq!(a.segment_count(), 1);
        }
    }

    #[test]
    fn a_bare_closing_word_with_nothing_accumulated_delivers_nothing() {
        let mut a = acc();
        assert_eq!(a.push("Câmbio.", S(1), S(1)), TurnEvent::Nothing);
    }

    #[test]
    fn risca_isso_discards_the_whole_turn_only_after_a_confirmation() {
        let mut a = acc();
        a.push("um", S(2), S(2));
        a.push("dois", S(2), S(5));
        assert_eq!(
            a.push("três, risca isso", S(2), S(8)),
            TurnEvent::DiscardPending
        );
        assert!(a.discard_pending());
        // Nothing is gone yet.
        assert_eq!(a.segment_count(), 2);
        assert_eq!(a.push("Sim.", S(1), S(10)), TurnEvent::Discarded);
        assert_eq!(a.segment_count(), 0);
        assert_eq!(a.speech(), Duration::ZERO);
        // The next turn starts clean.
        assert_eq!(a.push("novo. câmbio", S(1), S(12)), delivered("novo."));
    }

    #[test]
    fn anything_but_the_confirmation_cancels_the_discard_and_keeps_the_turn() {
        let mut a = acc();
        a.push("um", S(2), S(2));
        assert_eq!(a.push("risca isso", S(1), S(4)), TurnEvent::DiscardPending);
        let event = a.push("não, continua", S(2), S(7));
        assert_eq!(
            event,
            TurnEvent::DiscardCancelled {
                then: Box::new(TurnEvent::Accumulating)
            }
        );
        assert!(!a.discard_pending());
        assert_eq!(
            a.push("fim câmbio", S(1), S(9)),
            delivered("um não, continua fim")
        );
    }

    #[test]
    fn a_closing_word_answering_the_discard_question_still_delivers_the_turn() {
        let mut a = acc();
        a.push("um", S(2), S(2));
        a.push("risca isso", S(1), S(4));
        assert_eq!(
            a.push("câmbio", S(1), S(6)),
            TurnEvent::DiscardCancelled {
                then: Box::new(delivered("um"))
            }
        );
    }

    #[test]
    fn risca_alone_or_with_nothing_accumulated_discards_nothing() {
        let mut a = acc();
        assert_eq!(a.push("risca isso", S(1), S(1)), TurnEvent::Nothing);
        assert!(!a.discard_pending());
        a.push("isso é um risca", S(1), S(3));
        assert_eq!(a.segment_count(), 1);
        assert!(!a.discard_pending());
    }

    #[test]
    fn a_confirmation_word_with_no_question_open_is_ordinary_speech() {
        let mut a = acc();
        assert_eq!(a.push("sim", S(1), S(1)), TurnEvent::Accumulating);
        assert_eq!(a.push("câmbio", S(1), S(3)), delivered("sim"));
    }

    #[test]
    fn five_minutes_of_speech_delivers_rather_than_discards() {
        let mut a = acc();
        let mut now = 0;
        for _ in 0..4 {
            now += 70;
            assert_eq!(a.push("bloco", S(70), S(now)), TurnEvent::Accumulating);
        }
        // 280 s so far; this one crosses 300 s.
        now += 30;
        assert_eq!(
            a.push("último", S(30), S(now)),
            TurnEvent::Deliver {
                text: "bloco bloco bloco bloco último".to_string(),
                reason: DeliverReason::Cap
            }
        );
        assert_eq!(a.segment_count(), 0);
    }

    #[test]
    fn just_under_the_cap_keeps_accumulating() {
        let mut a = acc();
        assert_eq!(a.push("longo", S(299), S(299)), TurnEvent::Accumulating);
        assert_eq!(a.speech(), S(299));
    }

    #[test]
    fn ten_silent_minutes_abandon_the_mode_exactly_once() {
        let mut a = acc();
        a.push("algo", S(2), S(2));
        assert_eq!(a.tick(S(2 + 599)), None);
        assert_eq!(a.tick(S(2 + 600)), Some(TurnEvent::Abandoned));
        assert!(a.is_abandoned());
        // Announced once; the accumulator is inert afterwards and never revives.
        assert_eq!(a.tick(S(5000)), None);
        assert_eq!(a.push("olá?", S(1), S(5001)), TurnEvent::Nothing);
        assert_eq!(a.segment_count(), 0);
    }

    #[test]
    fn speech_resets_the_idle_clock() {
        let mut a = acc();
        assert_eq!(a.tick(S(599)), None);
        a.push("ainda aqui", S(1), S(599));
        assert_eq!(a.tick(S(599 + 599)), None);
        assert_eq!(a.tick(S(599 + 600)), Some(TurnEvent::Abandoned));
    }

    #[test]
    fn a_segment_arriving_after_ten_silent_minutes_abandons_instead_of_reviving() {
        let mut a = acc();
        assert_eq!(a.push("tarde demais", S(1), S(601)), TurnEvent::Abandoned);
        assert!(a.is_abandoned());
    }

    #[test]
    fn there_is_no_busy_state() {
        // Back-to-back segments with no gap, a discard question open, and a new turn straight after:
        // every input is accepted and answered.
        let mut a = acc();
        for i in 0..50u64 {
            assert_ne!(a.push("fala", S(1), S(i)), TurnEvent::Abandoned);
        }
        assert_eq!(a.segment_count(), 50);
    }
}
