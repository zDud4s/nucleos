//! Switches and caps of the answer check (§6.1, §9). Defaults are the safe ones: shadow mode.

use serde::{Deserialize, Serialize};

/// Calls per spec and per pass (§6.1).
pub const PER_SPEC_CAP: usize = 60;
/// Default global calls per UTC day.
pub const DEFAULT_DAILY_CAP: u32 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Classify and log verdicts; never close or suppress.
    #[default]
    Shadow,
    /// Rule 2 may close, `SUPERSEDED` may attach proposals.
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub daily_call_cap: u32,
    pub per_spec_cap: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Shadow,
            daily_call_cap: DEFAULT_DAILY_CAP,
            per_spec_cap: PER_SPEC_CAP,
        }
    }
}

impl Settings {
    pub fn is_live(&self) -> bool {
        self.mode == Mode::Live
    }

    /// The questions of one pass: the first `per_spec_cap`, in the order given (creation order).
    pub fn cap_pass<'a, T>(&self, questions: &'a [T]) -> &'a [T] {
        &questions[..questions.len().min(self.per_spec_cap)]
    }
}

/// Counts model calls per day. `day` is any stable string (`YYYY-MM-DD`); a new day resets it.
#[derive(Debug, Clone, Default)]
pub struct CallBudget {
    day: String,
    used: u32,
}

impl CallBudget {
    /// Takes one call; `false` when the daily cap is spent (the rule must stop, questions stay open).
    pub fn try_take(&mut self, day: &str, cap: u32) -> bool {
        if self.day != day {
            self.day = day.to_string();
            self.used = 0;
        }
        if self.used >= cap {
            return false;
        }
        self.used += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_shadow_with_the_spec_caps() {
        let s = Settings::default();
        assert!(!s.is_live());
        assert_eq!((s.daily_call_cap, s.per_spec_cap), (500, 60));
        let partial: Settings = serde_json::from_str(r#"{"mode":"live"}"#).unwrap();
        assert!(partial.is_live());
        assert_eq!(partial.per_spec_cap, 60);
    }

    #[test]
    fn per_spec_cap_keeps_the_oldest() {
        let s = Settings::default();
        let qs: Vec<u32> = (0..100).collect();
        assert_eq!(s.cap_pass(&qs).len(), 60);
        assert_eq!(s.cap_pass(&qs)[0], 0);
        assert_eq!(s.cap_pass(&qs[..3]).len(), 3);
    }

    #[test]
    fn daily_cap_stops_and_resets_next_day() {
        let mut b = CallBudget::default();
        assert!(b.try_take("d1", 2));
        assert!(b.try_take("d1", 2));
        assert!(!b.try_take("d1", 2));
        assert!(b.try_take("d2", 2));
    }
}
