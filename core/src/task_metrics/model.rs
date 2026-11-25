//! Closed vocabularies of task metrics: size classes and intervention kinds, and the pure
//! classification of an owner prompt.

use serde::Serialize;

/// The comparability bucket of a task: only tasks of the same class are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SizeClass {
    Small,
    Medium,
    Large,
    Huge,
}

impl SizeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            SizeClass::Small => "small",
            SizeClass::Medium => "medium",
            SizeClass::Large => "large",
            SizeClass::Huge => "huge",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "small" => Some(SizeClass::Small),
            "medium" => Some(SizeClass::Medium),
            "large" => Some(SizeClass::Large),
            "huge" => Some(SizeClass::Huge),
            _ => None,
        }
    }

    /// The class of a task by the number of leaf nodes its tree ran: 0-1 small, 2-4 medium, 5-10
    /// large, more huge.
    pub fn from_leaf_count(leaves: i64) -> Self {
        match leaves {
            i64::MIN..=1 => SizeClass::Small,
            2..=4 => SizeClass::Medium,
            5..=10 => SizeClass::Large,
            _ => SizeClass::Huge,
        }
    }
}

/// What the owner had to do for a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InterventionKind {
    StatusPing,
    Approval,
    Correction,
    Unblock,
}

impl InterventionKind {
    pub const ALL: [InterventionKind; 4] = [
        InterventionKind::StatusPing,
        InterventionKind::Approval,
        InterventionKind::Correction,
        InterventionKind::Unblock,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            InterventionKind::StatusPing => "status_ping",
            InterventionKind::Approval => "approval",
            InterventionKind::Correction => "correction",
            InterventionKind::Unblock => "unblock",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

/// The phrases that mark each kind of owner prompt. The caller supplies them (from the project's
/// configuration); a prompt is classified by the first kind, in the order of the fields, that has a
/// phrase it equals or opens with (case-insensitive, at a word boundary).
#[derive(Debug, Clone, Default)]
pub struct InterventionVocab {
    pub status_ping: Vec<String>,
    pub approval: Vec<String>,
    pub correction: Vec<String>,
    pub unblock: Vec<String>,
}

/// `prompt` is already trimmed and lower-cased.
fn opens_with(prompt: &str, phrase: &str) -> bool {
    let phrase = phrase.trim().to_lowercase();
    if phrase.is_empty() {
        return false;
    }
    let Some(rest) = prompt.strip_prefix(phrase.as_str()) else {
        return false;
    };
    // A phrase that ends in punctuation already closes the word.
    phrase.ends_with(|c: char| !c.is_alphanumeric())
        || rest
            .chars()
            .next()
            .is_none_or(|next| !next.is_alphanumeric())
}

/// The kind of an owner prompt, or `None` when it matches no phrase (a new instruction, not an
/// intervention).
pub fn classify_prompt(prompt: &str, vocab: &InterventionVocab) -> Option<InterventionKind> {
    let prompt = prompt.trim().to_lowercase();
    let groups = [
        (InterventionKind::StatusPing, &vocab.status_ping),
        (InterventionKind::Approval, &vocab.approval),
        (InterventionKind::Correction, &vocab.correction),
        (InterventionKind::Unblock, &vocab.unblock),
    ];
    groups
        .into_iter()
        .find(|(_, phrases)| phrases.iter().any(|p| opens_with(&prompt, p)))
        .map(|(kind, _)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocab() -> InterventionVocab {
        InterventionVocab {
            status_ping: vec!["status".into(), "still running".into()],
            approval: vec!["yes".into(), "go".into()],
            correction: vec!["no,".into(), "wrong".into()],
            unblock: vec!["use".into()],
        }
    }

    #[test]
    fn size_class_buckets_by_leaf_count() {
        assert_eq!(SizeClass::from_leaf_count(0), SizeClass::Small);
        assert_eq!(SizeClass::from_leaf_count(1), SizeClass::Small);
        assert_eq!(SizeClass::from_leaf_count(2), SizeClass::Medium);
        assert_eq!(SizeClass::from_leaf_count(4), SizeClass::Medium);
        assert_eq!(SizeClass::from_leaf_count(5), SizeClass::Large);
        assert_eq!(SizeClass::from_leaf_count(10), SizeClass::Large);
        assert_eq!(SizeClass::from_leaf_count(11), SizeClass::Huge);
    }

    #[test]
    fn vocabularies_round_trip() {
        for kind in InterventionKind::ALL {
            assert_eq!(InterventionKind::parse(kind.as_str()), Some(kind));
        }
        for class in [
            SizeClass::Small,
            SizeClass::Medium,
            SizeClass::Large,
            SizeClass::Huge,
        ] {
            assert_eq!(SizeClass::parse(class.as_str()), Some(class));
        }
        assert_eq!(InterventionKind::parse("other"), None);
        assert_eq!(SizeClass::parse("tiny"), None);
    }

    #[test]
    fn classifies_by_opening_phrase_at_a_word_boundary() {
        let v = vocab();
        assert_eq!(
            classify_prompt("Status?", &v),
            Some(InterventionKind::StatusPing)
        );
        assert_eq!(
            classify_prompt("  YES", &v),
            Some(InterventionKind::Approval)
        );
        assert_eq!(
            classify_prompt("no, use X", &v),
            Some(InterventionKind::Correction)
        );
        assert_eq!(
            classify_prompt("use the other path", &v),
            Some(InterventionKind::Unblock)
        );
        // "go" must not match "gone": word boundary.
        assert_eq!(classify_prompt("gone wrong", &v), None);
        assert_eq!(classify_prompt("build a new feature", &v), None);
    }

    #[test]
    fn empty_vocabulary_classifies_nothing() {
        assert_eq!(classify_prompt("yes", &InterventionVocab::default()), None);
    }
}
