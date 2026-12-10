//! Which feed messages went out lately, so the same one is not sent twice within a few minutes.
//! Memory only: after a restart a repeat can go out, and nothing is ever lost.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, TimeDelta, Utc};

/// How long a message sent silences its repeats. A repeat does not extend it.
const WINDOW: TimeDelta = TimeDelta::minutes(10);

/// What makes two feed lines the same message: the kind and the subject, or, for a line with no
/// subject, the kind and the rendered text.
pub(super) fn key(kind: &str, subject: Option<&str>, text: &str) -> String {
    match subject.filter(|s| !s.is_empty()) {
        Some(subject) => format!("{kind}\u{0}s{subject}"),
        None => format!("{kind}\u{0}t{text}"),
    }
}

/// When each `(channel, key)` was last sent.
#[derive(Debug, Default)]
pub struct Recent(Mutex<HashMap<(&'static str, String), DateTime<Utc>>>);

impl Recent {
    fn sent_at(&self) -> MutexGuard<'_, HashMap<(&'static str, String), DateTime<Utc>>> {
        // Every write leaves the map whole, so a poisoned lock is still good to read.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn contains(&self, channel: &'static str, key: &str, now: DateTime<Utc>) -> bool {
        self.sent_at()
            .get(&(channel, key.to_owned()))
            .is_some_and(|at| now.signed_duration_since(*at) < WINDOW)
    }

    /// Remembers what was just sent, and forgets what the window has passed. Called only once the
    /// send is committed: a failed pass must send again.
    pub(super) fn record(
        &self,
        channel: &'static str,
        keys: impl IntoIterator<Item = String>,
        now: DateTime<Utc>,
    ) {
        let mut sent = self.sent_at();
        sent.retain(|_, at| now.signed_duration_since(*at) < WINDOW);
        for key in keys {
            sent.insert((channel, key), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    #[test]
    fn a_key_is_silenced_for_ten_minutes_on_its_channel() {
        let recent = Recent::default();
        recent.record("telegram", ["k".to_owned()], at(0));
        assert!(recent.contains("telegram", "k", at(9)));
        assert!(!recent.contains("telegram", "k", at(10)));
        assert!(!recent.contains("telegram", "other", at(1)));
        assert!(!recent.contains("slack", "k", at(1)));
    }

    #[test]
    fn the_subject_decides_when_there_is_one_and_the_text_when_not() {
        assert_eq!(key("k", Some("node:1"), "a"), key("k", Some("node:1"), "b"));
        assert_ne!(key("k", Some("node:1"), "a"), key("k", Some("node:2"), "a"));
        assert_ne!(key("k", Some("node:1"), "a"), key("j", Some("node:1"), "a"));
        assert_eq!(key("k", None, "a"), key("k", None, "a"));
        assert_ne!(key("k", None, "a"), key("k", None, "b"));
    }
}
