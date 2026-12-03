//! The owner's two switches over the area-principles machinery, as the `area` settings document.
//!
//! Both are off by default, so the machinery spends no tokens until the owner turns it on:
//! - `study`: the study loop may queue and launch study agents, and principles on trial are put in
//!   prompts.
//! - `exam`: the exam may run and its verdict may promote or expire a trial row. It is only
//!   effective together with `study` ([`AreaConfig::exam_on`]); a write that asks for `exam` with
//!   `study` off is refused by [`Document::finish`].
//!
//! Readers go through [`study_enabled`] and [`exam_enabled`], which read the current snapshot at each
//! call, so a change applies at the next loop tick with no restart.

use serde::{Deserialize, Serialize};

use crate::settings::{Document, Kind, Scope};

/// `area` settings: whether the area principles are studied and examined.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AreaConfig {
    /// Study: research agents may study the areas, and principles on trial are shown to agents. Off by default.
    pub study: bool,
    /// Exam: trial principles are examined and the verdict promotes or expires them; needs study on. Off by default.
    pub exam: bool,
}

impl AreaConfig {
    /// Whether the study loop may launch study agents.
    pub fn study_on(&self) -> bool {
        self.study
    }

    /// The effective exam switch: the exam can never be on while study is off.
    pub fn exam_on(&self) -> bool {
        self.study && self.exam
    }
}

impl Document for AreaConfig {
    const NAME: &'static str = "area";
    const KIND: Kind = Kind::Machine;
    fn finish(self) -> Result<Self, String> {
        if self.exam && !self.study {
            return Err("the exam cannot be turned on while study is off".to_owned());
        }
        Ok(self)
    }
}

/// The stored document, or the defaults (both off) when none is stored. Sync: a snapshot read.
pub fn current() -> AreaConfig {
    (*crate::settings::get::<AreaConfig>(&Scope::Machine)).clone()
}

/// Whether the study loop may launch study agents, and trial principles may enter prompts.
pub fn study_enabled() -> bool {
    current().study_on()
}

/// Whether the exam may run and its verdict may act (study and exam both on).
pub fn exam_enabled() -> bool {
    current().exam_on()
}

/// Test helper: this thread reads a settings handle holding the given `area` document.
#[cfg(test)]
pub(crate) mod testing {
    use super::AreaConfig;
    use crate::settings::testing::{Scoped, scope};
    use crate::settings::{Scope, Settings, Snapshot};

    /// The raw document is published as a stored row would be (no `finish`), so the effective-value
    /// rule can be tested with `exam` on and `study` off.
    pub(crate) fn scoped(study: bool, exam: bool) -> Scoped {
        let snapshot =
            Snapshot::default().with_document(&Scope::Machine, AreaConfig { study, exam });
        scope(Settings::from_snapshot(snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::scoped;
    use super::*;

    #[test]
    fn both_switches_default_to_off() {
        assert_eq!(
            AreaConfig::default(),
            AreaConfig {
                study: false,
                exam: false
            }
        );
        assert!(!study_enabled() && !exam_enabled());
        let decoded: AreaConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(decoded, AreaConfig::default());
        assert!(
            crate::settings::doc_type("area")
                .and_then(|doc| (doc.default_json)())
                .is_some_and(|body| body == serde_json::json!({"study": false, "exam": false}))
        );
    }

    #[test]
    fn the_exam_is_effective_only_with_study_on() {
        for (study, exam, want_study, want_exam) in [
            (false, false, false, false),
            (true, false, true, false),
            (false, true, false, false),
            (true, true, true, true),
        ] {
            let _guard = scoped(study, exam);
            assert_eq!(study_enabled(), want_study, "study={study} exam={exam}");
            assert_eq!(exam_enabled(), want_exam, "study={study} exam={exam}");
        }
    }

    #[test]
    fn saving_exam_on_with_study_off_is_refused() {
        let refused = AreaConfig {
            study: false,
            exam: true,
        }
        .finish()
        .unwrap_err();
        assert!(refused.contains("study"), "{refused}");
        for (study, exam) in [(false, false), (true, false), (true, true)] {
            assert!(AreaConfig { study, exam }.finish().is_ok());
        }
    }

    #[test]
    fn a_scoped_handle_does_not_leak_past_its_guard() {
        {
            let _guard = scoped(true, true);
            assert!(study_enabled());
        }
        assert!(!study_enabled());
    }
}
