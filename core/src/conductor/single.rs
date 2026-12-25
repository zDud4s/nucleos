//! One conductor per project (spec gates-sob-carga, G5): the registry the conductor hook's
//! `UserPromptSubmit` writes to through `POST /conductor/register`.
//!
//! In memory on purpose: it only feeds a one-line, non-blocking warning, so losing it on a daemon
//! restart costs at most one missed warning, and it needs no table or migration. (Editing this file
//! also invalidates a test binary a shared target directory built in another checkout.)

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Duration, Utc};

/// How long a conductor session counts as active after its last registered prompt.
pub const ACTIVE_WINDOW_MINUTES: i64 = 30;

/// `project -> session_id -> last prompt`.
#[derive(Debug, Default)]
pub struct Registry {
    sessions: Mutex<HashMap<String, HashMap<String, DateTime<Utc>>>>,
}

impl Registry {
    /// Records `session_id` as a conductor of `project` at `now` and returns the OTHER sessions of
    /// that project seen within the active window, sorted. Stale entries are dropped as it goes.
    pub fn register(&self, project: &str, session_id: &str, now: DateTime<Utc>) -> Vec<String> {
        let window = Duration::minutes(ACTIVE_WINDOW_MINUTES);
        let mut projects = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        projects.retain(|_, sessions| {
            sessions.retain(|_, seen| now.signed_duration_since(*seen) <= window);
            !sessions.is_empty()
        });
        let sessions = projects.entry(project.to_owned()).or_default();
        let mut others: Vec<String> = sessions
            .keys()
            .filter(|id| id.as_str() != session_id)
            .cloned()
            .collect();
        others.sort();
        sessions.insert(session_id.to_owned(), now);
        others
    }
}

/// The daemon's registry.
pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

/// The key of a project as the hook names it: its state directory, compared case- and
/// separator-insensitively so `C:\x` and `c:/x/` are the same project.
pub fn project_key(project: &str) -> String {
    project
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};

    use super::{Registry, project_key};

    #[test]
    fn the_second_conductor_sees_the_first() {
        let registry = Registry::default();
        let now = Utc::now();
        assert!(registry.register("p", "s1", now).is_empty());
        assert_eq!(registry.register("p", "s2", now), vec!["s1".to_owned()]);
        // The first one's next prompt sees the second.
        assert_eq!(registry.register("p", "s1", now), vec!["s2".to_owned()]);
    }

    #[test]
    fn the_same_session_again_is_alone() {
        let registry = Registry::default();
        let now = Utc::now();
        registry.register("p", "s1", now);
        assert!(registry.register("p", "s1", now).is_empty());
    }

    #[test]
    fn other_projects_do_not_count() {
        let registry = Registry::default();
        let now = Utc::now();
        registry.register("p", "s1", now);
        assert!(registry.register("q", "s2", now).is_empty());
    }

    #[test]
    fn a_conductor_silent_for_more_than_30_minutes_is_gone() {
        let registry = Registry::default();
        let now = Utc::now();
        registry.register("p", "s1", now - Duration::minutes(31));
        assert!(registry.register("p", "s2", now).is_empty());
        registry.register("p", "s3", now - Duration::minutes(29));
        assert_eq!(registry.register("p", "s4", now), vec!["s2", "s3"]);
    }

    #[test]
    fn project_keys_ignore_case_and_separators() {
        assert_eq!(
            project_key(r"C:\Users\x\state\"),
            project_key("c:/users/x/state")
        );
    }
}
